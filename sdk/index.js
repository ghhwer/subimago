// The Subimago SDK: Linux machines in the browser, booted from releases. What is exported here is the public API; the demo in
// examples/demo uses nothing else (tests/sdk.test.mjs checks that). What a release is made of is no concern of an app's.

export { Machine } from './machine.js';
export { coresProblem } from './builds.js';
export { Remote } from './remote.js';
export { hasMemory64 } from './emulator.js';

// What this browser keeps: releases, and secrets.
export { keptReleases, dropReleases, savedSecrets, saveSecret, deleteSecret, secretFromFile } from './local.js';
