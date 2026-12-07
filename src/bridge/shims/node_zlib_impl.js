// ext:bridge_ext/shims/node_zlib_impl.js -- node:zlib shim facade (v0.1.150 P1a).
// Promise surface is FROZEN (probe-nodecompat / docs face): inflateRawSync(data)
// / deflateRawSync(data) -- raw deflate only, no zlib/gzip container members
// (a 0x78 container payload passed to inflateRawSync is rejected, node raw
// semantics). The flate2 primitives + op wrapper live in
// src/bridge/node_compat.rs; ops arrive via globalThis.__ojShimOps (bootstrap.js
// bridge: this module's referrer -- ojshim:* or the lazy loader -- cannot import
// ext:core/ops). The export structure, whitelist trap and message copy are
// frozen and pinned by tests (node_compat_tests.rs).
import { Buffer } from "ext:bridge_ext/shims/vendor_buffer.js";

const MOD = "node:zlib";

function notInSurface(name) {
  return new Error(
    MOD + "." + name + " is not in oj's shim surface (see probe-nodecompat)"
  );
}

function ops() {
  const o = globalThis.__ojShimOps;
  if (!o) {
    throw new Error(MOD + ": ops bridge missing (bootstrap mounts __ojShimOps)");
  }
  return o;
}

function toBytes(v) {
  if (typeof v === "string") return Buffer.from(v, "utf8");
  if (v instanceof Uint8Array) return v;
  if (v instanceof ArrayBuffer) return new Uint8Array(v);
  if (ArrayBuffer.isView(v)) {
    return new Uint8Array(v.buffer, v.byteOffset, v.byteLength);
  }
  throw new TypeError(
    MOD + ": input must be a string, ArrayBuffer or TypedArray view"
  );
}

function raw(opKind, v) {
  return Buffer.from(new Uint8Array(ops().zlib(opKind, toBytes(v))));
}

function inflateRawSync(data) {
  return raw("inflate", data);
}

function deflateRawSync(data) {
  return raw("deflate", data);
}

const surface = {
  inflateRawSync: inflateRawSync,
  deflateRawSync: deflateRawSync,
};

// Whitelist face: any member outside the frozen surface throws the frozen copy.
// Symbol probes (engine machinery: then / toStringTag / ...) read as undefined
// -- only string names are surfaced. Own members only: `name in target` would
// let prototype-chain members (.constructor / .toString) slip the whitelist.
export default new Proxy(surface, {
  get(target, name) {
    if (typeof name === "string") {
      if (Object.prototype.hasOwnProperty.call(target, name)) return target[name];
      throw notInSurface(name);
    }
    return undefined;
  },
});

export { inflateRawSync, deflateRawSync };
