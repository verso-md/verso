// Writes crates/verso-cli/THIRD-PARTY-NOTICES.txt: the licenses and copyright
// notices of the other projects' code in the `verso` binary.
//
//   node scripts/notices/generate.mjs           write the file
//   node scripts/notices/generate.mjs --check   fail if it is out of date
//
// Run it with `just notices` or `just notices-check`. It needs cargo-about, the
// packages in ui/node_modules, and network access. See docs/dev/releasing.md,
// "Third-party notices".
//
// It fails, rather than leave something out, on anything new that needs a
// person to look at it: a license that isn't allowed, or a package with none, a
// license text without its copyright line, C code or licenses inside a crate, or
// a library that Rust's toolchain links. Each message says what to do.

import { execFile, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { promisify } from 'node:util';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(HERE, '../..');
const UI = path.join(ROOT, 'ui');
const ABOUT_TOML = path.join(HERE, 'about.toml');
const OUTPUT = path.join(ROOT, 'crates/verso-cli/THIRD-PARTY-NOTICES.txt');

// Other versions can find other texts. CI installs this one too (ci.yml).
const CARGO_ABOUT = '0.9.3';

// --- Rust: about.toml has the allowed licenses ---

// Crates that offer Apache-2.0, among others, and have no license text, neither
// in the package nor in their repository. Apache-2.0 asks for a copy of the
// license. MIT also asks for the copyright line, which we would have to make up.
const NO_TEXT_USE_APACHE = ['htmlescape', 'objc2-core-foundation', 'objc2-core-services'];

// Licenses of code inside a crate, in files that cargo-about doesn't report.
// `null`: nothing to add, for the reason given.
const LICENSES_INSIDE_CRATES = {
  'ring third_party/fiat/LICENSE': 'Apache-2.0',
  // The same code is offered under Apache-2.0, which cargo-about reports.
  'ring src/polyfill/once_cell/LICENSE-MIT': null,
  'regex-syntax src/unicode_tables/LICENSE-UNICODE': 'Unicode-DFS-2016',
  // zstd offers GPL-2.0 or BSD-3-Clause; BSD-3-Clause is used, and reported.
  'zstd-sys zstd/COPYING': null,
};

// Crates that compile C or assembly code, and whose it is.
const COMPILES_C = {
  'libsqlite3-sys': 'SQLite, in texts/sqlite.txt',
  psm: 'its own',
  ring: 'its own, and what its license files and LICENSES_INSIDE_CRATES name',
  stacker: 'its own',
  'zstd-sys': 'zstd, whose license cargo-about reports',
};

// What Rust's toolchain links into a build. Update texts/rust.txt with this.
const TOOLCHAIN_LIBRARIES = new Set(
  `addr2line adler2 alloc cfg_if compiler_builtins core getopts gimli hashbrown libc memchr
  miniz_oxide object panic_abort panic_unwind proc_macro profiler_builtins rustc_demangle
  rustc_literal_escaper rustc_std_workspace_alloc rustc_std_workspace_core
  rustc_std_workspace_std std std_detect sysroot test unwind`.split(/\s+/),
);

// --- npm ---

// The licenses allowed for npm packages. Ask a maintainer before adding one.
const NPM_ALLOWED = new Set(['MIT', 'ISC', 'BSD-2-Clause', 'BSD-3-Clause', 'Apache-2.0']);

// Packages that need a decision or a text. Each applies only while the package
// declares the license in `declared` (and has the `version`, if given), so a
// change is looked at again.
//   license  the one used
//   preface  a file in texts/ to put before the license text
//   text     a file in texts/ to use as the license text
const NPM_PACKAGES = {
  dompurify: { declared: '(MPL-2.0 OR Apache-2.0)', license: 'Apache-2.0' },
  // EPL-2.0 asks to say where the source code can be found.
  elkjs: {
    declared: 'EPL-2.0 OR GPL-3.0-or-later',
    version: '0.12.1',
    license: 'EPL-2.0',
    preface: 'elkjs.txt',
  },
  // Its license is in README.md.
  fastdom: { declared: 'MIT', version: '1.0.12', license: 'MIT', text: 'fastdom.txt' },
  // Its Readme.md has the copyright line, and links to the MIT license.
  format: { declared: undefined, version: '0.2.2', license: 'MIT', text: 'format.txt' },
  // Has the MIT license's text, but no `license` in package.json.
  khroma: { declared: undefined, license: 'MIT' },
};

// Code that the build tools add to the UI.
const VIRTUAL_MODULES = { 'vite/': 'vite', 'rolldown/': 'rolldown' };

// File types in the built UI that are known to have no third-party content but
// what this script finds. A font or an image needs its own notice.
const UI_ASSETS = /\.(js|css|html|json)$/;

// ---

const problems = [];
const problem = (message) => problems.push(message);

const readText = (name) => clean(fs.readFileSync(path.join(HERE, 'texts', name), 'utf8'));
const compare = (a, b) => (a < b ? -1 : a > b ? 1 : 0);

/** The text with plain line ends, and without blank lines around it. */
function clean(text) {
  return text
    .replace(/^\uFEFF/, '')
    .replace(/\r\n?/g, '\n')
    .replace(/[ \t\f]+$/gm, '')
    .replace(/^\n+|\n+$/g, '');
}

/** To recognize a text that is only wrapped or indented differently. */
const words = (text) => text.replace(/\s+/g, ' ').trim();

const RUN = { cwd: ROOT, encoding: 'utf8', maxBuffer: 1 << 28 };

function run(command, args, options = {}) {
  return execFileSync(command, args, { ...RUN, stdio: ['ignore', 'pipe', 'inherit'], ...options });
}

/** Like `run`, but other work goes on meanwhile. */
async function runAsync(command, args, options = {}) {
  const { stdout, stderr } = await promisify(execFile)(command, args, { ...RUN, ...options });
  process.stderr.write(stderr);
  return stdout;
}

/** Collects license texts, with the packages that each applies to. */
class Notices {
  groups = new Map();
  packages = new Map();

  /** `declared` is what the package says, if that isn't just `license`. */
  add({ name, version, declared, license, text, about }) {
    const id = version ? `${name} ${version}` : name;
    if (!about) (this.packages.get(id) ?? this.packages.set(id, new Set()).get(id)).add(license);
    const label = declared && declared !== license ? `${id} (${declared})` : id;
    text = clean(text);
    const key = `${license}\n${about ?? ''}\n${words(text)}`;
    const group = this.groups.get(key) ?? { license, about, text, labels: new Set() };
    group.labels.add(label);
    this.groups.set(key, group);
  }

  hasText(text) {
    return [...this.groups.values()].some((group) => words(group.text) === words(text));
  }

  toString() {
    const line = '-'.repeat(80);
    return [...this.groups.values()]
      .map((group) => ({ ...group, labels: [...group.labels].sort(compare) }))
      .sort(
        (a, b) =>
          compare(a.labels[0], b.labels[0]) ||
          compare(a.about ?? '', b.about ?? '') ||
          compare(a.license, b.license) ||
          compare(a.text, b.text),
      )
      .map(({ license, about, labels, text }) =>
        [line, about ?? license, '', ...labels.map((l) => `  ${l}`), line, '', text, ''].join('\n'),
      )
      .join('\n');
  }
}

/** Files named like a license or notice under `dir`, relative to it. */
function licenseFiles(dir) {
  return fs
    .readdirSync(dir, { recursive: true, withFileTypes: true })
    .filter((f) => f.isFile() && /^(licen[cs]e|copying|notice|copyright|unlicense)/i.test(f.name))
    .map((f) => path.relative(dir, path.join(f.parentPath, f.name)).replaceAll(path.sep, '/'))
    .sort(compare);
}

// --- Rust crates ---

async function rustCrates() {
  const manifest = 'crates/verso-cli/Cargo.toml';
  const version = await runAsync('cargo', ['about', '--version']).catch(() => 'no cargo-about');
  if (version.trim() !== `cargo-about ${CARGO_ABOUT}`) {
    throw new Error(
      `this needs cargo-about ${CARGO_ABOUT}, and found ${version.trim()}. ` +
        `Run: cargo install --locked cargo-about@${CARGO_ABOUT}`,
    );
  }

  // cargo-about checks the licenses. It leaves out crates used only for
  // building or testing, but not procedural macros, which run in the compiler;
  // `cargo tree` can tell which those are.
  const report = JSON.parse(
    await runAsync('cargo', [
      ...['about', 'generate', '--format', 'json', '--locked', '--fail'],
      ...['-c', ABOUT_TOML, '-m', manifest],
    ]),
  );
  const targets = fs
    .readFileSync(ABOUT_TOML, 'utf8')
    .match(/^targets = \[([^\]]*)\]/m)[1]
    .match(/[\w-]+/g);
  const linked = new Set(
    run('cargo', [
      ...['tree', '-p', 'verso-cli', '--locked', '-e', 'normal,no-proc-macro'],
      ...['--prefix', 'none', '-f', '{p}'],
      ...targets.flatMap((target) => ['--target', target]),
    ])
      .split('\n')
      .filter(Boolean)
      .map((line) => line.split(' ').slice(0, 2).join(' ').replace(' v', ' ')),
  );
  const own = ['verso-cli', 'verso-core'];
  const inBinary = (crate) => !own.includes(crate.name) && linked.has(`${crate.name} ${crate.version}`);

  const notices = new Notices();
  const crates = report.crates.map((c) => c.package).filter(inBinary);
  const missing = [...linked].filter(
    (id) => !own.includes(id.split(' ')[0]) && !crates.some((c) => `${c.name} ${c.version}` === id),
  );
  if (missing.length) problem(`cargo-about doesn't report: ${missing.join(', ')}`);

  // One file can have the texts of several licenses, all of which apply.
  const files = new Map();
  for (const { id, text, source_path, used_by } of report.licenses) {
    for (const { crate } of used_by.filter((u) => inBinary(u.crate))) {
      const key = `${crate.id}\n${words(text)}`;
      const file = files.get(key) ?? { crate, text, source_path, ids: new Set() };
      files.set(key, file);
      file.ids.add(id);
    }
  }

  const apache = report.licenses.find((l) => l.id === 'Apache-2.0' && !l.source_path)?.text;
  for (const { crate, text, source_path, ids } of files.values()) {
    const license = [...ids].sort(compare).join(' AND ');
    const entry = { name: crate.name, version: crate.version, declared: crate.license };
    if (NO_TEXT_USE_APACHE.includes(crate.name)) {
      if (!apache) problem(`${crate.name}: no plain Apache-2.0 text to use`);
      else if (source_path) problem(`${crate.name} has a license text now; remove it from NO_TEXT_USE_APACHE`);
      else if (!/Apache-2\.0/.test(crate.license)) problem(`${crate.name} no longer offers Apache-2.0`);
      else notices.add({ ...entry, license: 'Apache-2.0', text: apache });
    } else if (/<(year|owner|copyright holders?)>/i.test(text)) {
      problem(
        `${crate.name} ${crate.version}: no ${license} text in the package. ` +
          `Find it in ${crate.repository}, and add a \`clarify\` entry to scripts/notices/about.toml.`,
      );
    } else {
      notices.add({ ...entry, license, text });
    }
  }

  for (const crate of crates) {
    const dir = path.dirname(crate.manifest_path);
    const entry = { name: crate.name, version: crate.version };
    for (const file of licenseFiles(dir)) {
      const text = fs.readFileSync(path.join(dir, file), 'utf8');
      if (!file.includes('/')) {
        if (/^(notice|copyright)/i.test(file)) notices.add({ ...entry, about: `${file} of`, text });
        continue;
      }
      const key = `${crate.name} ${file}`;
      if (key in LICENSES_INSIDE_CRATES) {
        const license = LICENSES_INSIDE_CRATES[key];
        if (license) notices.add({ ...entry, license, text });
      } else if (!notices.hasText(text)) {
        problem(`${key}: a license inside the crate. Read it, then add it to LICENSES_INSIDE_CRATES in generate.mjs.`);
      }
    }
    const compilesC = crate.dependencies.some((d) => d.kind === 'build' && /^(cc|cmake|nasm-rs)$/.test(d.name));
    if (compilesC && !(crate.name in COMPILES_C)) {
      problem(
        `${crate.name} ${crate.version} compiles C code. Check whose it is and that its license is in ` +
          `the notices, then add the crate to COMPILES_C in generate.mjs.`,
      );
    }
  }
  return { notices, crates };
}

/** The SQLite version that libsqlite3-sys contains. */
function sqliteVersion(crates) {
  const crate = crates.find((c) => c.name === 'libsqlite3-sys');
  const header = path.join(path.dirname(crate.manifest_path), 'sqlite3/sqlite3.h');
  return fs.readFileSync(header, 'utf8').match(/^#define SQLITE_VERSION\s+"([^"]+)"/m)[1];
}

function checkToolchain() {
  const dir = run('rustc', ['--print', 'target-libdir']).trim();
  for (const file of fs.readdirSync(dir)) {
    const name = file.match(/^lib(\w+)-[0-9a-f]+\.rlib$/)?.[1];
    if (name && !TOOLCHAIN_LIBRARIES.has(name)) {
      problem(
        `Rust's standard library now has ${name}. If it is linked into programs, add its license to ` +
          `scripts/notices/texts/rust.txt. Then add it to TOOLCHAIN_LIBRARIES in generate.mjs.`,
      );
    }
  }
}

// --- npm packages ---

function addNpmPackage(notices, { name, version, license: declared, text, dir }) {
  const id = `${name} ${version}`;
  const known = Object.hasOwn(NPM_PACKAGES, name) ? NPM_PACKAGES[name] : undefined;
  if (known && (known.declared !== declared || (known.version ?? version) !== version)) {
    return problem(`${id} (${declared ?? 'no license'}) changed. Check its entry in NPM_PACKAGES in generate.mjs.`);
  }
  const license = known?.license ?? declared;
  if (!known && !NPM_ALLOWED.has(license)) {
    return problem(
      `${id}: ${license ? `the license ${license} isn't allowed` : 'no license in its package.json'}. ` +
        `If a maintainer agrees to it, add it to NPM_ALLOWED or NPM_PACKAGES in generate.mjs.`,
    );
  }
  if (known?.text) text = readText(known.text);
  if (!text) return problem(`${id}: no license text. Add one with an entry in NPM_PACKAGES in generate.mjs.`);
  if (known?.preface) text = `${readText(known.preface)}\n\n${clean(text)}`;
  notices.add({ name, version, declared, license, text });
  for (const file of fs.readdirSync(dir).filter((f) => /^(notice|copyright)/i.test(f)).sort(compare)) {
    notices.add({ name, version, about: `${file} of`, text: fs.readFileSync(path.join(dir, file), 'utf8') });
  }
}

/** The directory of the package in node_modules that has a module. */
const packageDir = (id) => id.match(/^.*\/node_modules\/(?:@[^/]+\/)?[^/]+/)?.[0];

const readPackage = (dir) => JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8'));

function licenseText(dir) {
  const file = fs.readdirSync(dir).sort(compare).find((f) => /^(licen[cs]e|copying)/i.test(f));
  return file && fs.readFileSync(path.join(dir, file), 'utf8');
}

async function npmPackages() {
  // Vite reports the packages it bundles, with their license texts.
  const { build } = await import(pathToFileURL(path.join(UI, 'node_modules/vite/dist/node/index.js')));
  const result = await build({
    root: UI,
    configFile: path.join(UI, 'vite.config.ts'),
    logLevel: 'error',
    build: { write: false, sourcemap: false, license: { fileName: 'licenses.json' } },
  });
  const output = [result].flat().flatMap((r) => r.output);
  for (const { fileName } of output) {
    if (!UI_ASSETS.test(fileName)) problem(`${fileName} is in the built UI. Add its notice, then its type to UI_ASSETS.`);
  }
  const report = JSON.parse(output.find((o) => o.fileName === 'licenses.json').source);

  const modules = [...new Set(output.flatMap((o) => o.moduleIds ?? []))].map((id) => id.replace(/[?#].*$/, ''));
  const dirs = new Map();
  for (const dir of new Set(modules.map(packageDir).filter(Boolean))) {
    const { name, version } = readPackage(dir);
    dirs.set(`${name} ${version}`, dir);
  }

  const notices = new Notices();
  for (const { name, version, identifier, text } of report) {
    const dir = dirs.get(`${name} ${version}`);
    if (!dir) problem(`${name} ${version}: can't find its directory`);
    else addNpmPackage(notices, { name, version, license: identifier, text, dir });
  }

  for (const id of modules.filter((m) => m.startsWith('\0'))) {
    const prefix = Object.keys(VIRTUAL_MODULES).find((p) => id.startsWith(`\0${p}`));
    if (!prefix) {
      problem(`${id.slice(1)}: whose code is this? Add it to VIRTUAL_MODULES in generate.mjs.`);
      continue;
    }
    const dir = path.join(UI, 'node_modules', VIRTUAL_MODULES[prefix]);
    // Vite's file goes on with the licenses of what the build tool itself uses.
    const text = licenseText(dir)?.split('\n# Licenses of bundled dependencies')[0];
    addNpmPackage(notices, { ...readPackage(dir), text, dir });
  }

  await addPrebundled(notices, modules);
  return notices;
}

/**
 * Some packages contain others that they were built with, which Vite can't see.
 * esbuild leaves a comment with the path of each module, and pnpm's paths have
 * the version: `// ../../node_modules/.pnpm/js-yaml@4.3.2/node_modules/js-yaml/…`.
 * These packages aren't in ui/node_modules, so get them from the registry.
 *
 * Also adds the copyright comments in the modules, as minifying removes them.
 */
async function addPrebundled(notices, modules) {
  const specs = new Set();
  for (const id of modules.filter(packageDir)) {
    const source = fs.readFileSync(id, 'utf8');
    for (const [, file] of source.matchAll(/^\s*\/\/ (\S*node_modules\/\S+)$/gm)) {
      const name = packageDir(`/${file}`).split('/node_modules/').pop();
      const store = `/${file}`.match(/\/node_modules\/\.pnpm\/([^/]+)\/node_modules\//)?.[1] ?? '';
      const prefix = `${name.replace('/', '+')}@`;
      const version = store.startsWith(prefix) && store.slice(prefix.length).match(/^\d+\.\d+\.\d+[^_(]*/)?.[0];
      if (version) specs.add(`${name}@${version}`);
      else problem(`${id} contains ${file}, of an unknown version`);
    }
    const { name, version } = readPackage(packageDir(id));
    for (const [comment] of source.matchAll(/\/\*[^]*?\*\//g)) {
      if (/copyright|@license|licensed under|\(c\) \d{4}/i.test(comment)) {
        const text = comment.replace(/^\/\*+!?|\*+\/$/g, '').replace(/^[ \t]*\* ?/gm, '');
        notices.add({ name, version, about: 'Comments in the source code of', text });
      }
    }
  }
  if (!specs.size) return;

  const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'verso-notices-'));
  try {
    // `npm pack` only downloads: it runs none of the packages' scripts.
    const args = ['pack', '--json', '--ignore-scripts', '--pack-destination', temp];
    const packed = JSON.parse(await runAsync('npm', [...args, ...[...specs].sort(compare)], { cwd: temp }));
    for (const [i, { filename }] of Object.values(packed).entries()) {
      const dir = path.join(temp, String(i));
      fs.mkdirSync(dir);
      run('tar', ['-xzf', path.join(temp, filename), '-C', dir, '--strip-components=1']);
      const { name, version, license } = readPackage(dir);
      specs.delete(`${name}@${version}`);
      addNpmPackage(notices, { name, version, license, text: licenseText(dir), dir });
    }
    if (specs.size) problem(`not downloaded: ${[...specs].join(', ')}`);
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
}

// --- The file ---

function section(title, body) {
  const line = '='.repeat(80);
  return `${line}\n${title}\n${line}\n\n${clean(body)}\n`;
}

function summary(title, notices) {
  const counts = new Map();
  for (const licenses of notices.packages.values()) {
    const key = [...licenses].sort(compare).join(' + ');
    counts.set(key, (counts.get(key) ?? 0) + 1);
  }
  console.log(`${title}: ${notices.packages.size}`);
  for (const [license, count] of [...counts].sort((a, b) => b[1] - a[1] || compare(a[0], b[0]))) {
    console.log(`  ${String(count).padStart(4)}  ${license}`);
  }
}

async function main() {
  checkToolchain();
  const [rust, npm] = await Promise.all([rustCrates(), npmPackages()]);
  if (problems.length) {
    throw new Error(`the third-party notices need attention:\n${[...new Set(problems)].map((p) => `  - ${p}`).join('\n')}`);
  }

  const file = [
    `The \`verso\` program contains code from the projects below, under their own
licenses. verso itself is under the MIT license, in LICENSE.

Each license is followed by the projects it applies to. What a project declares
is in parentheses if it differs, such as a choice of several licenses.

Generated by \`just notices\`. Don't edit this file.
`,
    section('Rust crates', rust.notices.toString()),
    section(`SQLite ${sqliteVersion(rust.crates)} (public domain)`, readText('sqlite.txt')),
    section('Rust standard library', readText('rust.txt')),
    section('Linux builds: C library and unwinder', readText('linux.txt')),
    section('Web UI: npm packages', npm.toString()),
  ].join('\n');

  summary('Rust crates', rust.notices);
  summary('npm packages', npm);
  const relative = path.relative(ROOT, OUTPUT);
  if (!process.argv.includes('--check')) {
    fs.writeFileSync(OUTPUT, file);
    console.log(`Wrote ${relative}`);
    return;
  }
  const current = fs.existsSync(OUTPUT) ? fs.readFileSync(OUTPUT, 'utf8') : '';
  if (current === file) {
    console.log(`${relative} is up to date`);
    return;
  }
  const temp = path.join(fs.mkdtempSync(path.join(os.tmpdir(), 'verso-notices-')), path.basename(OUTPUT));
  fs.writeFileSync(temp, file);
  try {
    run('git', ['--no-pager', 'diff', '--no-index', '--stat', '-p', OUTPUT, temp], { stdio: 'inherit' });
  } catch {
    // It exits with 1 when the files differ.
  }
  throw new Error(`${relative} is out of date. Run \`just notices\` and commit the result.`);
}

main().catch((error) => {
  console.error(`error: ${error.message}`);
  process.exit(1);
});
