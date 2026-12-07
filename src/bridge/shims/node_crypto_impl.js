// ext:bridge_ext/shims/node_crypto_impl.js -- node:crypto shim facade (v0.1.150 P1a).
// Promise surface is FROZEN (probe-nodecompat / docs face): createHash(algo)
// [md5/sha1/sha256; update/digest('hex'|'base64'|buffer)], createHmac(algo, key),
// pbkdf2Sync(password, salt, iterations, keylen, digest), randomBytes(n),
// createCipheriv(algo, key, iv) / createDecipheriv(algo, key, iv)
// [aes-128/192/256-cbc + rc4; PKCS#7 padding JS-side, rc4 = no iv, no padding].
// The Rust primitives landed in src/bridge/node_compat.rs (v0.1.150 P1a / T1).
// The function bodies below are BEHAVIOR STUBS until T3 wires the ops: T3's
// diff must be body-only -- the export structure, whitelist trap and message
// copy are frozen and pinned by tests (node_compat_tests.rs).
const MOD = "node:crypto";

function notWired(name) {
  return new Error(MOD + "." + name + " requires ops wiring (T3)");
}
function notInSurface(name) {
  return new Error(
    MOD + "." + name + " is not in oj's shim surface (see probe-nodecompat)"
  );
}

function createHash(algo) {
  throw notWired("createHash");
}
function createHmac(algo, key) {
  throw notWired("createHmac");
}
function pbkdf2Sync(password, salt, iterations, keylen, digest) {
  throw notWired("pbkdf2Sync");
}
function randomBytes(n) {
  throw notWired("randomBytes");
}
function createCipheriv(algo, key, iv) {
  throw notWired("createCipheriv");
}
function createDecipheriv(algo, key, iv) {
  throw notWired("createDecipheriv");
}

const surface = {
  createHash: createHash,
  createHmac: createHmac,
  pbkdf2Sync: pbkdf2Sync,
  randomBytes: randomBytes,
  createCipheriv: createCipheriv,
  createDecipheriv: createDecipheriv,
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

export {
  createHash,
  createHmac,
  pbkdf2Sync,
  randomBytes,
  createCipheriv,
  createDecipheriv,
};
