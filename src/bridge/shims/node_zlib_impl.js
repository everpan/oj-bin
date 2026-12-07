// ext:bridge_ext/shims/node_zlib_impl.js -- node:zlib shim facade (v0.1.150 P1a).
// Promise surface is FROZEN (probe-nodecompat / docs face): inflateRawSync(data)
// / deflateRawSync(data) -- raw deflate only, no zlib/gzip container members.
// The flate2 primitives landed in src/bridge/node_compat.rs (v0.1.150 P1a / T1).
// The function bodies below are BEHAVIOR STUBS until T3 wires the ops: T3's
// diff must be body-only -- the export structure, whitelist trap and message
// copy are frozen and pinned by tests (node_compat_tests.rs).
const MOD = "node:zlib";

function notWired(name) {
  return new Error(MOD + "." + name + " requires ops wiring (T3)");
}
function notInSurface(name) {
  return new Error(
    MOD + "." + name + " is not in oj's shim surface (see probe-nodecompat)"
  );
}

function inflateRawSync(data) {
  throw notWired("inflateRawSync");
}
function deflateRawSync(data) {
  throw notWired("deflateRawSync");
}

const surface = {
  inflateRawSync: inflateRawSync,
  deflateRawSync: deflateRawSync,
};

// Whitelist face: any member outside the frozen surface throws the frozen copy
// (T3 reuses this). Symbol probes (engine machinery: then / toStringTag / ...)
// read as undefined -- only string names are surfaced.
export default new Proxy(surface, {
  get(target, name) {
    if (typeof name === "string") {
      if (name in target) return target[name];
      throw notInSurface(name);
    }
    return undefined;
  },
});

export { inflateRawSync, deflateRawSync };
