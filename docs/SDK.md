# The SDK

Linux machines in your web page, started and used from JavaScript. You need the SDK's files, two headers on your page, and [a server](SERVER.md) that has
[a release](RELEASES.md).

## Add it to your site

The [downloads](https://github.com/ghhwer/subimago/releases/latest) have it as `subimago-sdk-VERSION.tar.gz`: JavaScript modules and WebAssembly, with nothing
to bundle. Unpack it where your web server finds it, here as `/sdk`.

**Send your page with these two headers**, over https or from localhost:

```
Cross-Origin-Opener-Policy: same-origin
Cross-Origin-Embedder-Policy: require-corp
```

Only then does a browser let a page share memory between its Workers, which every machine needs. Without them `Machine.boot()` fails with an error that says
what is missing, and `pageProblem()` says it beforehand. They are for the whole page: it can then load things from other sites only if those allow it, and loses
touch with pop-ups of other sites, such as for signing in.

## Boot a release

```js
import { Machine, Remote } from '/sdk/index.js';

const remote = new Remote('https://subimago.example');       // your subimago-server
const release = await remote.release('acme/python');         // the newest version; acme/python@0.1.0 stays at that one
const machine = await Machine.boot({ release, memoryMib: 512, network: true });
```

- **Releases.** `remote.releases()` lists the names that the server has, with their versions, the newest first.
- **Size.** Without `memoryMib`, `spaceMib` and `cores` a machine has 256 MiB of memory, can write 256 MiB, and has one core. From 2 GiB of memory on it runs
  on the 64-bit build, which is slower, and which not every browser has what it takes for.
- **Network.** None, unless you ask for it with `network: true`. It goes through the server, which has to [know your app](SERVER.md#who-may-use-the-network).
- **Files** are loaded while the machine runs: what it asks for first, and the rest in the background. `loadAhead: false` leaves out the rest, which saves
  memory and traffic, and makes programs wait when they first need something.

## Run commands

```js
const { stdout, stderr, exitCode } = await machine.exec('sort data.txt | uniq', { timeoutMs: 10_000 });

const tests = machine.spawn(['npm', 'test'], { cwd: '/root/app' });
for await (const bytes of tests.stdout) show(bytes);          // as it comes
console.log((await tests.exited).exitCode);
```

You can ask for commands right after `boot()`: they wait until the machine is up. They run as root in root's home folder unless told otherwise. A command is
over when its own process ends, whatever it left running.

## Show a terminal

```js
const shell = machine.terminal({ cols: term.cols, rows: term.rows });   // `term` is from xterm.js
shell.on('data', (bytes) => term.write(bytes));
term.onData((text) => shell.write(text));
term.onResize((size) => shell.resize(size));
```

There can be several. Closing one, with `shell.close()`, ends what runs in it.

## Read and write files

```js
await machine.writeFile('/root/data.txt', 'b\na\n');
const text = await machine.readFile('/root/data.txt', 'utf-8');
```

**What a machine changed is gone when it stops.** Read what you want to keep before you call `machine.stop()`; `machine.changes()` lists what there is.

## Values that a release asks for

A release can have [files that need a key](RECIPES.md#files-that-need-a-key). `release.secrets` has the names of the values, and `boot()` takes them:

```js
const machine = await Machine.boot({ release, secrets: { API_KEY: key } });
```

They stay in the browser. So that your users need not type them each time, you can keep them there:

```js
await saveSecret('API_KEY', key, release);
const secrets = Object.fromEntries(await savedSecrets(release));        // the next time, for boot()
```

A value belongs to one release of one server, whatever its version: no other release gets it. It is not encrypted, so whoever can use the browser profile, or
run a script on your site, can read it.

**A machine can read the values you give it and, with a network, send them anywhere.** Only give them to releases you trust.

## Keep a release in the browser

```js
await release.keep({ progress: (done, total) => { bar.value = done / total; } });
```

This downloads all of it, so that it boots without waiting. If it is interrupted, call it again for the rest. Another version then needs only what is new in it.
`keptReleases()` lists what is there, and `dropReleases()` removes it. This is no offline mode: the server is still asked which release a name stands for.

## The rest

`index.js` lists all that the SDK exports, and the comments in `machine.js`, `remote.js` and `local.js` describe every option.
[The demo app](../examples/demo/README.md) is a whole page built on it.
