//! Fonts a config brings along, beside the ones installed on the system.

use std::sync::Mutex;

use cosmic_text::FontSystem;

static FONTS: Mutex<Vec<&'static [u8]>> = Mutex::new(Vec::new());

/// Make the faces of a font file (TrueType, OpenType, a collection) available
/// to labels by their family name. Call it before the compositor runs: the
/// font systems are built when it starts.
pub fn add(data: &'static [u8]) {
    FONTS.lock().unwrap().push(data);
}

/// The system's fonts and the config's.
pub(crate) fn system() -> FontSystem {
    let mut system = FontSystem::new();
    for data in FONTS.lock().unwrap().iter() {
        system.db_mut().load_font_data(data.to_vec());
    }
    system
}
