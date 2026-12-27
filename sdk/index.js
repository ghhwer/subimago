// The Subimago SDK: Linux machines in the browser, booted from layers. What is exported here is the public API; the
// demo in examples/demo uses nothing else (tests/sdk.test.mjs checks that).

export { Machine } from './machine.js';
export { LayerServer, checkLayer, paramsOf } from './layer-server.js';
export { hasMemory64 } from './emulator.js';

// Looking at layers, and which go together.
export { parseManifest, mergeStack, layerView, buildIndex, listDir, search, fmtBytes, fmtMode, compatibleStack, dependencyTree } from './layers.js';

// Making layers: from files, and with commands run in a machine.
export { buildLayer, joinLayers, placeholders, stackId } from './layers.js';
export { parseCommands, runCommands } from './recipe.js';

// What this browser keeps: copies of layers, and secrets.
export { keptLayers, keptBytes, dropLayers, savedSecrets, saveSecret, deleteSecret, secretFromFile } from './local.js';
