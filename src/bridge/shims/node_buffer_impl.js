// ext:bridge_ext/shims/node_buffer_impl.js -- node:buffer shim facade (v0.1.150 P1a).
// Buffer carrier = vendored feross/buffer 6.0.3 (provenance + transform recipe
// in vendor_buffer.js). Both files are lazy ESM (BRIDGE_LAZY_ESM); the static
// ext: import here is the same channel as sql_parse_impl.js ->
// vendor_sql_parser.js (v0.1.143 precedent), so the vendor body only parses on
// first use. Frozen promise face (probe-nodecompat pins it; the devkit
// api-manual section 5 table mirrors this list): Buffer.from / alloc / allocUnsafe / concat /
// isBuffer / isEncoding / byteLength / Buffer.Buffer + the prototype read/write
// family. feross' INSPECT_MAX_BYTES / kMaxLength / SlowBuffer live on the
// vendored exports object, which is dropped by the transform -- they are NOT
// re-exported and stay out of the face.
import { Buffer } from "ext:bridge_ext/shims/vendor_buffer.js";

// Node/feross parity one-liner (same as the upstream browser build): makes the
// common destructure `const { Buffer } = require('buffer')` work.
Buffer.Buffer = Buffer;

export default Buffer;
export { Buffer };
