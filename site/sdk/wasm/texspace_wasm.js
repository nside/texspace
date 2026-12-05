import init, {
  TexspaceWasm,
  TxgClient,
  encodeSpatialJson,
  parseDirectLocationJson,
} from "../../wasm/texspace_wasm.js?v=26";

export { TexspaceWasm, TxgClient, encodeSpatialJson, parseDirectLocationJson };

const WASM_BIN_URL = new URL("../../wasm/texspace_wasm_bg.wasm?v=26", import.meta.url);

export default function initSiteWasm(moduleOrPath) {
  return init(moduleOrPath !== undefined ? moduleOrPath : { module_or_path: WASM_BIN_URL });
}
