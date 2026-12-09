import assert from "node:assert/strict";
import { test } from "node:test";
import {
  configureOutputs,
  outputByName,
  takePendingDisplayConfig,
  updateOutputState,
} from "../packages/shoji_wm/src/output";

test("vrr reaches the compositor with an output's config, and only when set", () => {
  updateOutputState({
    "DP-1": { name: "DP-1", position: { x: 0, y: 0 }, scale: 1, availableModes: [] },
    "eDP-1": { name: "eDP-1", position: { x: 0, y: 0 }, scale: 1, availableModes: [] },
  });
  configureOutputs(() => ({
    "DP-1": { mode: "extend", vrr: true },
    "eDP-1": { mode: "extend" },
  }));
  const config = takePendingDisplayConfig();
  assert.equal(config?.["DP-1"]?.vrr, true);
  assert.equal(config?.["eDP-1"]?.vrr, undefined);
  assert.equal(JSON.stringify(config?.["eDP-1"]).includes("vrr"), false);
});

test("an output reports whether vrr is on and why not", () => {
  updateOutputState({
    "DP-1": {
      name: "DP-1",
      position: { x: 0, y: 0 },
      scale: 1,
      availableModes: [],
      vrr: "active",
    },
    "eDP-1": {
      name: "eDP-1",
      position: { x: 0, y: 0 },
      scale: 1,
      availableModes: [],
      vrr: "needsModeset",
    },
  });
  assert.equal(outputByName("DP-1")?.vrr, "active");
  assert.equal(outputByName("eDP-1")?.vrr, "needsModeset");
});

test("an output reports its scanout and tearing state", () => {
  updateOutputState({
    "DP-1": {
      name: "DP-1",
      position: { x: 0, y: 0 },
      scale: 1,
      availableModes: [],
      scanout: "primary",
      tearing: "cursorVisible",
    },
    "eDP-1": { name: "eDP-1", position: { x: 0, y: 0 }, scale: 1, availableModes: [] },
  });
  assert.equal(outputByName("DP-1")?.scanout, "primary");
  assert.equal(outputByName("DP-1")?.tearing, "cursorVisible");
  assert.equal(outputByName("eDP-1")?.scanout, undefined);
});
