//! The dmabuf feedback of one output, from the formats of the GPU clients render on by
//! default (the main device) and of the GPU compositing the output.
//!
//! A client walks the tranches in order and takes the first modifiers it can render with.
//! On an output of another GPU than the main device, that GPU's tranches come first: a
//! client rendering on it (a game on the discrete GPU) gets its own modifiers, scanout ones
//! first, and a client on the main device finds only the LINEAR in them it shares with the
//! other GPU, which that GPU can import. The scanout tranches of such an output leave LINEAR
//! out: a buffer allocated by the other GPU is never flipped there.

use smithay::{
    backend::allocator::{Format, Modifier, format::FormatSet},
    reexports::wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags,
    wayland::dmabuf::{DmabufFeedback, DmabufFeedbackBuilder},
};

use super::{SurfaceDmabufFeedback, is_nvidia_compressed_modifier};

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Tranche {
    pub device: libc::dev_t,
    pub flags: TrancheFlags,
    pub formats: Vec<Format>,
}

/// What `DmabufFeedbackBuilder` is given: the main device and its formats (the last
/// tranche), and the preference tranches before them.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct FeedbackPlan {
    pub main_device: libc::dev_t,
    pub main_formats: Vec<Format>,
    pub tranches: Vec<Tranche>,
}

impl FeedbackPlan {
    fn build(&self) -> std::io::Result<DmabufFeedback> {
        self.tranches.iter().fold(
            DmabufFeedbackBuilder::new(self.main_device, self.main_formats.iter().copied()),
            |builder, tranche| {
                builder.add_preference_tranche(
                    tranche.device,
                    tranche.flags,
                    tranche.formats.iter().copied(),
                    4u32..=6,
                )
            },
        )
        .build()
    }

    /// For the log: each tranche as `device:flags:count`, main last.
    pub fn summary(&self) -> String {
        self.tranches
            .iter()
            .map(|tranche| {
                format!(
                    "{}:{}:{}",
                    tranche.device,
                    if tranche.flags.contains(TrancheFlags::Scanout) {
                        "scanout"
                    } else {
                        "sampling"
                    },
                    tranche.formats.len()
                )
            })
            .chain(std::iter::once(format!(
                "{}:main:{}",
                self.main_device,
                self.main_formats.len()
            )))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

pub(super) struct FeedbackInputs<'a> {
    pub main_device: libc::dev_t,
    /// What the main device's renderer imports.
    pub main_formats: &'a FormatSet,
    pub output_device: libc::dev_t,
    /// What the renderer compositing the output imports.
    pub output_formats: &'a FormatSet,
    pub primary_plane_formats: &'a FormatSet,
    pub primary_or_overlay_plane_formats: &'a FormatSet,
}

/// `(render, scanout)`: the feedback while the output composites every client buffer, and
/// while it may put them on planes.
pub(super) fn plan_surface_feedback(inputs: &FeedbackInputs<'_>) -> (FeedbackPlan, FeedbackPlan) {
    let same_gpu = inputs.main_device == inputs.output_device;
    let sorted = |formats: &mut Vec<Format>| {
        formats.sort_by_key(|format| (format.code as u32, u64::from(format.modifier)))
    };
    let mut output_scanout_formats = inputs
        .output_formats
        .iter()
        .filter(|format| !is_nvidia_compressed_modifier(format.modifier))
        .copied()
        .collect::<Vec<_>>();
    sorted(&mut output_scanout_formats);
    let plane_scanout = |planes: &FormatSet| {
        let mut formats = output_scanout_formats
            .iter()
            .filter(|format| planes.contains(format))
            .filter(|format| same_gpu || format.modifier != Modifier::Linear)
            .copied()
            .collect::<Vec<_>>();
        sorted(&mut formats);
        formats
    };
    let primary_scanout = plane_scanout(inputs.primary_plane_formats);
    let primary_or_overlay_scanout = plane_scanout(inputs.primary_or_overlay_plane_formats);
    let mut main_formats = inputs.main_formats.iter().copied().collect::<Vec<_>>();
    sorted(&mut main_formats);
    let mut output_formats = inputs.output_formats.iter().copied().collect::<Vec<_>>();
    sorted(&mut output_formats);

    let scanout_tranches = [primary_scanout, primary_or_overlay_scanout]
        .into_iter()
        .map(|formats| Tranche {
            device: inputs.output_device,
            flags: TrancheFlags::Scanout,
            formats,
        });
    if same_gpu {
        let render = FeedbackPlan {
            main_device: inputs.main_device,
            main_formats,
            tranches: Vec::new(),
        };
        let scanout = FeedbackPlan {
            main_device: inputs.main_device,
            main_formats: output_scanout_formats,
            tranches: scanout_tranches.collect(),
        };
        return (render, scanout);
    }
    let sampling = |formats: Vec<Format>| Tranche {
        device: inputs.output_device,
        flags: TrancheFlags::Sampling,
        formats,
    };
    let render = FeedbackPlan {
        main_device: inputs.main_device,
        main_formats: main_formats.clone(),
        tranches: vec![sampling(output_formats)],
    };
    let scanout = FeedbackPlan {
        main_device: inputs.main_device,
        main_formats,
        tranches: scanout_tranches
            .chain(std::iter::once(sampling(output_scanout_formats)))
            .collect(),
    };
    (render, scanout)
}

pub(super) fn build_surface_feedback(
    render: &FeedbackPlan,
    scanout: &FeedbackPlan,
) -> std::io::Result<SurfaceDmabufFeedback> {
    Ok(SurfaceDmabufFeedback {
        render: render.build()?,
        scanout: scanout.build()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::backend::allocator::Fourcc;

    const INTEL: libc::dev_t = 0xe280;
    const NVIDIA: libc::dev_t = 0xe281;

    const INTEL_TILED: [u64; 4] = [
        0x0100_0000_0000_0001,
        0x0100_0000_0000_0002,
        0x0100_0000_0000_0009,
        0x0100_0000_0000_000a,
    ];
    /// NVIDIA's own XR24/AR24 modifiers on this RTX: block linear, the 0x...e0... ones
    /// compressed.
    const NVIDIA_OWN: [u64; 4] = [
        0x0300_0000_0060_6014,
        0x0300_0000_0060_6015,
        0x0300_0000_00e0_8014,
        0x0300_0000_00e0_8015,
    ];

    fn formats(modifiers: impl IntoIterator<Item = u64>) -> FormatSet {
        let modifiers = modifiers.into_iter().collect::<Vec<_>>();
        [Fourcc::Xrgb8888, Fourcc::Argb8888]
            .into_iter()
            .flat_map(|code| {
                modifiers.iter().map(move |modifier| Format {
                    code,
                    modifier: Modifier::from(*modifier),
                })
            })
            .collect()
    }

    fn intel() -> FormatSet {
        formats(std::iter::once(0).chain(INTEL_TILED))
    }

    /// Texture formats: LINEAR is external-only there but importable.
    fn nvidia() -> FormatSet {
        formats(std::iter::once(0).chain(NVIDIA_OWN))
    }

    /// What a client rendering with `supported` allocates for XR24: the modifiers of the first
    /// tranche it shares any with, the main tranche last, as Mesa's and NVIDIA's WSI do.
    fn allocated(plan: &FeedbackPlan, supported: &FormatSet) -> Vec<u64> {
        plan.tranches
            .iter()
            .map(|tranche| tranche.formats.clone())
            .chain(std::iter::once(plan.main_formats.clone()))
            .map(|formats| {
                formats
                    .into_iter()
                    .filter(|format| format.code == Fourcc::Xrgb8888 && supported.contains(format))
                    .map(|format| u64::from(format.modifier))
                    .collect::<Vec<_>>()
            })
            .find(|modifiers| !modifiers.is_empty())
            .unwrap_or_default()
    }

    fn aoc(main: &FormatSet) -> (FeedbackPlan, FeedbackPlan) {
        let planes = nvidia();
        plan_surface_feedback(&FeedbackInputs {
            main_device: INTEL,
            main_formats: main,
            output_device: NVIDIA,
            output_formats: &nvidia(),
            primary_plane_formats: &planes,
            primary_or_overlay_plane_formats: &planes,
        })
    }

    #[test]
    fn a_game_on_the_discrete_gpus_output_gets_its_scanout_modifiers_first() {
        let (_, scanout) = aoc(&intel());
        let first = &scanout.tranches[0];
        assert_eq!(first.device, NVIDIA);
        assert!(first.flags.contains(TrancheFlags::Scanout));
        assert_eq!(
            allocated(&scanout, &nvidia()),
            vec![NVIDIA_OWN[0], NVIDIA_OWN[1]],
            "the uncompressed block linear modifiers, no LINEAR"
        );
        assert_eq!(scanout.main_device, INTEL);
    }

    #[test]
    fn an_intel_client_on_the_discrete_gpus_output_is_steered_to_linear() {
        let (render, scanout) = aoc(&intel());
        assert_eq!(allocated(&scanout, &intel()), vec![0]);
        assert_eq!(allocated(&render, &intel()), vec![0]);
    }

    #[test]
    fn a_game_on_the_discrete_gpus_output_without_direct_scanout_renders_its_own_layout() {
        let (render, _) = aoc(&intel());
        let modifiers = allocated(&render, &nvidia());
        assert!(modifiers.contains(&NVIDIA_OWN[0]));
        assert_eq!(render.tranches[0].device, NVIDIA);
    }

    #[test]
    fn a_game_on_the_integrated_gpus_output_is_steered_to_linear() {
        let planes = intel();
        let (render, scanout) = plan_surface_feedback(&FeedbackInputs {
            main_device: INTEL,
            main_formats: &intel(),
            output_device: INTEL,
            output_formats: &intel(),
            primary_plane_formats: &planes,
            primary_or_overlay_plane_formats: &planes,
        });
        assert_eq!(allocated(&scanout, &nvidia()), vec![0]);
        assert_eq!(allocated(&render, &nvidia()), vec![0]);
        assert_eq!(allocated(&scanout, &intel())[0], 0);
    }

    /// The single-GPU feedback is the one ShojiWM has always sent: the renderer's formats, and
    /// for scanout the same less NVIDIA's compressed modifiers, after the plane tranches.
    #[test]
    fn one_gpu_sends_what_it_always_has() {
        let planes = formats([0, NVIDIA_OWN[0], NVIDIA_OWN[2]]);
        let (render, scanout) = plan_surface_feedback(&FeedbackInputs {
            main_device: NVIDIA,
            main_formats: &nvidia(),
            output_device: NVIDIA,
            output_formats: &nvidia(),
            primary_plane_formats: &planes,
            primary_or_overlay_plane_formats: &planes,
        });
        assert!(render.tranches.is_empty());
        assert_eq!(render.main_formats.len(), nvidia().iter().count());
        assert_eq!(scanout.tranches.len(), 2);
        let modifiers = |formats: &[Format]| {
            let mut modifiers = formats
                .iter()
                .map(|format| u64::from(format.modifier))
                .collect::<Vec<_>>();
            modifiers.sort();
            modifiers.dedup();
            modifiers
        };
        assert_eq!(modifiers(&scanout.tranches[0].formats), vec![0, NVIDIA_OWN[0]]);
        assert_eq!(
            modifiers(&scanout.main_formats),
            vec![0, NVIDIA_OWN[0], NVIDIA_OWN[1]]
        );
    }

    #[test]
    fn the_plans_build() {
        let (render, scanout) = aoc(&intel());
        let built = build_surface_feedback(&render, &scanout).unwrap();
        assert!(built.render != built.scanout);
        assert_eq!(
            scanout.summary(),
            format!("{NVIDIA}:scanout:4 {NVIDIA}:scanout:4 {NVIDIA}:sampling:6 {INTEL}:main:10")
        );
    }
}
