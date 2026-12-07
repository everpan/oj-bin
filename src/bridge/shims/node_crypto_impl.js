// ext:bridge_ext/shims/node_crypto_impl.js -- node:crypto shim facade (v0.1.150 P1a).
// Promise surface is FROZEN (probe-nodecompat / docs face): createHash(algo)
// [md5/sha1/sha256; update/digest('hex'|'base64'|buffer)], createHmac(algo, key),
// pbkdf2Sync(password, salt, iterations, keylen, digest), randomBytes(n),
// createCipheriv(algo, key, iv) / createDecipheriv(algo, key, iv)
// [aes-128/192/256-cbc + rc4; rc4 = no iv, no padding; aes = PKCS#7 padding in
// the op]. Rust primitives + op wrappers live in src/bridge/node_compat.rs.
// Ops reach the facade through globalThis.__ojShimOps (bootstrap.js bridge:
// this module's referrer -- ojshim:* or the lazy loader -- cannot import
// ext:core/ops). Vendored feross Buffer (6.0.3) does all string/encoding work.
// The export structure, whitelist trap and message copy are frozen and pinned
// by tests (node_compat_tests.rs).
import { Buffer } from "ext:bridge_ext/shims/vendor_buffer.js";

const MOD = "node:crypto";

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

function concat(chunks) {
  const out = new Uint8Array(chunks.reduce((n, c) => n + c.length, 0));
  let at = 0;
  for (const c of chunks) {
    out.set(c, at);
    at += c.length;
  }
  return out;
}

function encoded(bytes, enc) {
  if (enc === undefined || enc === "buffer") return Buffer.from(bytes);
  if (enc === "hex") return Buffer.from(bytes).toString("hex");
  if (enc === "base64") return Buffer.from(bytes).toString("base64");
  throw new TypeError(MOD + ": digest encoding must be 'hex', 'base64' or omitted");
}

function createHash(algo) {
  const a = String(algo).toLowerCase();
  const chunks = [];
  return {
    update(data) {
      chunks.push(toBytes(data));
      return this;
    },
    digest(enc) {
      return encoded(new Uint8Array(ops().digest(a, concat(chunks))), enc);
    },
  };
}

function createHmac(algo, key) {
  const a = String(algo).toLowerCase();
  const k = toBytes(key);
  const chunks = [];
  return {
    update(data) {
      chunks.push(toBytes(data));
      return this;
    },
    digest(enc) {
      return encoded(new Uint8Array(ops().hmac(a, k, concat(chunks))), enc);
    },
  };
}

function pbkdf2Sync(password, salt, iterations, keylen, digest) {
  // mirror of op_nc_pbkdf2 keylen gate (1MiB, exclusive >); keep the two in sync.
  if (keylen > 1048576) throw new Error("pbkdf2: keylen exceeds 1MiB limit");
  // node's historical default digest is sha1; the frozen face always passes it.
  const a = digest === undefined ? "sha1" : String(digest).toLowerCase();
  return Buffer.from(
    new Uint8Array(ops().pbkdf2(toBytes(password), toBytes(salt), iterations, keylen, a))
  );
}

function randomBytes(n) {
  return Buffer.from(new Uint8Array(ops().random(n)));
}

// Cipher contract: update() accumulates and returns an empty Buffer; final()
// runs ONE op call over the whole input (CBC/RC4 one-shot -- no chunked-update
// IV chaining needed). Streaming chunk semantics are not part of the frozen
// promise face; setAutoPadding is not promised (PKCS#7 is fixed, op-side).
// Gates (whitelist / key length / iv / rc4 empty key) fire at createCipheriv
// time (node fail-fast ergonomics) with the same frozen copies the op enforces
// -- mirror of op_nc_cipher; keep the two in sync.
const CIPHER_KEY_LENS = {
  "aes-128-cbc": 16,
  "aes-192-cbc": 24,
  "aes-256-cbc": 32,
};

function cipherState(algo, key, iv, decrypt) {
  const a = String(algo).toLowerCase();
  const k = toBytes(key);
  let i;
  if (a === "rc4") {
    if (k.length === 0) throw new Error("rc4: key must not be empty");
    i = new Uint8Array(0);
  } else if (Object.prototype.hasOwnProperty.call(CIPHER_KEY_LENS, a)) {
    const klen = CIPHER_KEY_LENS[a];
    if (k.length !== klen) {
      throw new Error(a + ": key must be " + klen + " bytes (got " + k.length + ")");
    }
    if (iv === undefined || iv === null) {
      throw new Error(MOD + ".createCipheriv: " + a + " requires an iv");
    }
    i = toBytes(iv);
    if (i.length !== 16) {
      throw new Error("aes-cbc: iv must be 16 bytes (got " + i.length + ")");
    }
  } else {
    throw new Error("unsupported cipher: " + a);
  }
  const chunks = [];
  return {
    update(data) {
      chunks.push(toBytes(data));
      return Buffer.alloc(0);
    },
    final() {
      return Buffer.from(new Uint8Array(ops().cipher(a, k, i, concat(chunks), decrypt)));
    },
  };
}

function createCipheriv(algo, key, iv) {
  return cipherState(algo, key, iv, false);
}

function createDecipheriv(algo, key, iv) {
  return cipherState(algo, key, iv, true);
}

const surface = {
  createHash: createHash,
  createHmac: createHmac,
  pbkdf2Sync: pbkdf2Sync,
  randomBytes: randomBytes,
  createCipheriv: createCipheriv,
  createDecipheriv: createDecipheriv,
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

export {
  createHash,
  createHmac,
  pbkdf2Sync,
  randomBytes,
  createCipheriv,
  createDecipheriv,
};
