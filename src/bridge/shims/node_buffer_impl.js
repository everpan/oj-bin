// ext:bridge_ext/shims/node_buffer_impl.js -- node:buffer shim facade (v0.1.150 P1a).
// Buffer carrier = vendored feross/buffer 6.0.3 (provenance + transform recipe
// in vendor_buffer.js). Both files are lazy ESM (BRIDGE_LAZY_ESM); the static
// ext: import here is the same channel as sql_parse_impl.js ->
// vendor_sql_parser.js (v0.1.143 precedent), so the vendor body only parses on
// first use. Buffer keeps feross' full export face: from / alloc / allocUnsafe /
// concat / isBuffer / isEncoding / byteLength / INSPECT_MAX_BYTES / kMaxLength /
// SlowBuffer + the prototype read/write family.
import { Buffer } from "ext:bridge_ext/shims/vendor_buffer.js";

export default Buffer;
export { Buffer };
