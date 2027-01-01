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
// license text that is missing or that nobody has read, license files and C code
// inside a package, mentions of a license that isn't permissive, packages inside
// other packages, fonts and images, web workers, or a library that Rust's
// toolchain links. Each message says what to do.

import { execFile, execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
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

// What the crates that have a `clarify` entry in about.toml declare. cargo-about
// uses the license of the entry instead, so if a crate declares another one, look
// at both again.
const CLARIFIED = {
  chrono: 'MIT OR Apache-2.0',
  include_dir: 'MIT',
  ownedbytes: 'MIT',
  rmcp: 'Apache-2.0',
  'tantivy-bitpacker': 'MIT',
  'tantivy-columnar': 'MIT',
  'tantivy-common': 'MIT',
  'tantivy-query-grammar': 'MIT',
  'tantivy-sstable': 'MIT',
  'tantivy-stacker': 'MIT',
  'tantivy-tokenizer-api': 'MIT',
};

// Crates that are ports of other projects, or have code from them, without a
// copyright notice that the script could find. For each, files in texts/ that say
// whose code it is.
//
// Each entry is for one version. For another, look again: at the description, the
// README and the comments, for words like "port of", "fork of" and "adapted from".
//
// Left out, for the reason given:
//   fastdivide   a port of libdivide, whose zlib license asks for nothing in
//                binaries
//   getrandom    `rdrand.rs` is adapted from GPL-2.0 code of Linux, but is only for
//                other targets
//   libc         `_IOC` is adapted from GPL-2.0 code of Linux, but only calculates
//                constants, and no crate in the binary calls it
//   lz4_flex     a complete rewrite of the crate it was based on
//   polling      wrote its own code for Windows, instead of using wepoll
//   security-framework
//                its code based on libcurl is for TLS streams, which aren't used
//   spin, tower-http
//                the code based on folly, accept-encoding and dial9 is in features
//                that are off
//   code from Rust's standard library, or from a crate that is in the binary too:
//                the notices have those already
const PORTS = {
  'anstyle-parse@1.0.0': ['anstyle-parse.txt'],
  'bitpacking@0.9.3': ['bitpacking.txt'],
  // Its code from Android's is only for Android.
  'chrono@0.4.45': ['chrono.txt'],
  'clap_builder@4.6.7': ['clap_builder.txt'],
  'fastrand@2.5.0': ['fastrand.txt'],
  'hashbrown@0.17.1': ['hashbrown.txt'],
  'hyper-rustls@0.27.10': ['hyper-rustls.txt'],
  'jiff@1.1.1': ['jiff.txt'],
  'minimal-lexical@0.2.1': ['minimal-lexical.txt'],
  'mio@1.2.5': ['mio.txt'],
  'open@5.4.5': ['open.txt'],
  'rand@0.9.5': ['rand.txt'],
  'rustls-platform-verifier@0.7.1': ['rustls-platform-verifier.txt'],
  'similar@2.7.0': ['similar.txt'],
  'simdutf8@0.1.5': ['simdutf8.txt'],
  'sketches-ddsketch@0.4.2': ['sketches-ddsketch.txt'],
  'tokio-rustls@0.26.6': ['tokio-rustls.txt'],
  'zmij@1.0.23': ['zmij.txt'],
};

// Crates that compile C or assembly code, and whose it is.
const COMPILES_C = {
  'libsqlite3-sys': 'SQLite, in texts/sqlite.txt',
  psm: 'its own',
  ring: 'its own, and what its license files and source code name',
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

// --- Both ---

// The license texts that someone has read, and found that they ask for nothing but
// their notice. A license file whose text isn't here fails, whatever license the
// package declares, unless a list here has an entry for that package or file, or it
// is for a license that the package offers and that isn't used. The key is the
// checksum of its words, as `termsChecksum` calculates it.
const READ_TEXTS = {
  // The usual texts.
  '0cf21bdfd1964a97': 'MIT',
  '217da0747cec63a2': 'ISC',
  '30fe7ddd14f7f6d7': 'ISC, with "authors" for "author"',
  '5451ebe8a5e3be31': 'BSD-2-Clause',
  '60839f2dbdfbd042': 'BSD-3-Clause',
  '9b83d3dee0616d07': 'BSD-3-Clause, in other words',
  'c1c0704caa0bece8': 'Apache-2.0',
  '622fc03e7533c5f3': 'Apache-2.0, without the appendix',
  '1b8c5cd52eceb19a': 'Zlib',
  '53113a39b7925101': 'Unicode-3.0',
  'c87c6a77681a98fe': 'CC0-1.0',
  // The usual texts, with more that asks for nothing else, such as whose code it is.
  '06dd87a08346a080': 'd3-scale-chromatic: ISC, and Apache-2.0 for ColorBrewer',
  '09a19d4f7fca2720': 'rustls-webpki: ISC, except for files that are only for tests',
  '15554edf1c4199a4': 'zstd-sys: BSD-3-Clause for the bindings',
  '29e4e2398ccb6fb6': 'vite: MIT',
  '42f156585780b650': 'rmcp: Apache-2.0 and MIT; CC-BY-4.0 is only for documentation',
  '444153de48cd1055': 'zstd: BSD-3-Clause',
  '63c7f05ed888a7b3': 'zstd-sys: BSD-2-Clause for old formats',
  '7189abe44ea4c834': 'ICU4X: Unicode-3.0',
  '84f86420d5fcfb00': 'datasketches: Apache-2.0, and an empty list of other licenses',
  '88674fa0107a9a49': "ring: Apache-2.0 for BoringSSL's code; the others are only for tests and tools",
  '980e1dfd857f9dad': 'rolldown: MIT; it links to THIRD-PARTY-LICENSE, below',
  '9efb7d6dd90a03bc': 'measure_time: MIT',
  'b321d84ebc831301': 'lodash: MIT; CC0 is only for examples in the documentation',
  'c05f049443ecc231': 'atomic-waker, futures-lite: MIT and Apache-2.0, from other crates',
  'e2e177f0184dabb4': 'chrono: MIT or Apache-2.0',
  'ec5f61264f4904d1': 'marked: MIT, and BSD-3-Clause for Markdown',
  'fe9dc2ad80da41e2': 'dagre-d3-es: MIT',
  // Files that say which licenses apply, or whose code it is.
  '03e90c160423685f': 'datasketches',
  '0c0477a8c5929d5f': 'utf_types',
  '3bcdd7755ffb957f': 'ring',
  '3cd1a22d942b8b67': 'rustls-native-certs',
  '65e2a1d8464d9999': 'parking, unicode-normalization',
  '6da6244f094a341c': 'utf8_iter',
  '873ef84286d65485': 'encoding_rs',
  '89dc6f8c8ff42ffd': 'aho-corasick and others: MIT or Unlicense',
  '95871e002470ddbd': 'rustix',
  'a146f9f2c990e85e': 'typenum',
  'a488a7cfe1cbf3a5': "es-toolkit: lodash's, as above",
  'bfcf3e73cbc95d52': 'fastdivide',
  'd173949bf57df390': 'rand, rand_chacha, rand_core',
  'ef96696092298e06': 'linux-raw-sys',
};

// License files other than a package's own, and what was decided about them.
// Each applies to the text with this checksum (`shasum -a 256`, the first 16
// digits), so a changed one is looked at again.
//   license  that of the file, which goes into the notices
//   null     the file adds nothing, for the reason given
const LICENSE_FILES = {
  // For a test from Go and an example, which aren't in the library.
  'crossbeam-channel LICENSE-THIRD-PARTY': ['b16db96b93b1d7cf', null],
  // A template for the comment that says which licenses DOMPurify offers.
  'dompurify src/license_header': ['5803fa925ae1703b', null],
  // Part is based on code from Go.
  'minimal-lexical LICENSE.md': ['dbe1fff0fb1314b6', 'BSD-3-Clause'],
  'regex-syntax src/unicode_tables/LICENSE-UNICODE': ['74db5baf44a41b10', 'Unicode-DFS-2016'],
  'ring third_party/fiat/LICENSE': ['9eacbcb81be66084', 'Apache-2.0'],
  // The same code is offered under Apache-2.0, which cargo-about reports.
  'ring src/polyfill/once_cell/LICENSE-MIT': ['6ee2ed6c77710de9', null],
  // For Rollup and esbuild. The runtime that the UI has is based on esbuild's.
  'rolldown THIRD-PARTY-LICENSE': ['a877291d800ed436', 'MIT'],
  // APSL-2.0, for documentation taken from Apple, which isn't in the binary.
  'security-framework THIRD_PARTY': ['522fccc56dcbadbe', null],
  // The Apache-2.0 text, which cargo-about reports.
  'sync_wrapper LICENSE': ['0d542e0c8804e39a', null],
  // For type definitions from DefinitelyTyped.
  'vscode-languageserver-protocol thirdpartynotices.txt': ['9265d27cf75775aa', 'MIT'],
  // These name no third party. They offer the source code that some licenses ask
  // Microsoft for, and don't say of what.
  'vscode-jsonrpc thirdpartynotices.txt': ['a89123562fe364dc', null],
  'vscode-languageserver-textdocument thirdpartynotices.txt': ['a89123562fe364dc', null],
  'vscode-languageserver-types thirdpartynotices.txt': ['a89123562fe364dc', null],
  // zstd offers GPL-2.0 or BSD-3-Clause; BSD-3-Clause is used, and reported.
  'zstd-sys zstd/COPYING': ['f9c375a1be4a41f7', null],
};

// Source files that mention a license matched by NOT_PERMISSIVE, but whose code
// isn't under it, or not only.
const MENTIONS = new Set([
  // Says which licenses DOMPurify offers.
  'dompurify dist/purify.es.mjs',
  // Says that elkjs is under EPL-2.0. See texts/elkjs.txt.
  'elkjs lib/elk.bundled.js',
  // Based on GPL code, whose author allowed its use under pulldown-cmark's
  // license: https://github.com/raphlinus/pulldown-cmark/issues/507
  'pulldown-cmark src/utils.rs',
  // Based on code under CC0-1.0, which asks for nothing.
  'rustix src/backend/linux_raw/vdso.rs',
  // Mentions the license of the paper that describes the algorithm.
  'ryu src/lib.rs',
  // Only compiled with the feature `seekable`, which is off.
  'zstd-sys zstd/contrib/seekable_format/zstdseek_compress.c',
]);

// How zstd's files offer that choice.
const OFFERS_PERMISSIVE = /you may select, at your option, one of the above-listed licenses/i;

// Licenses that ask for more than their notice, or don't allow every use.
const NOT_PERMISSIVE =
  /general public licen[cs]e|\b[AL]?GPL|mozilla public|\bMPL\b|eclipse public|\bEPL\b|\bCDDL\b|apple public source|\bAPSL\b|creative commons|\bCC[- ]BY|server side public|\bSSPL\b|business source licen[cs]e|\bBUSL\b|open software licen[cs]e|\bOSL\b|commons clause|non-?commercial/i;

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
  // Its license is in README.md.
  jison: { declared: 'MIT', version: '0.4.18', license: 'MIT', text: 'jison.txt' },
  // Has the MIT license's text, but no `license` in package.json.
  khroma: { declared: undefined, license: 'MIT' },
};

// Code that the build tools add to the UI.
const VIRTUAL_MODULES = { 'vite/': 'vite', 'rolldown/': 'rolldown' };

// npm packages that contain others, or code based on them, that nothing but this
// list can tell. (Where a bundler leaves comments with paths, `addModule` finds
// them.) The versions of the others are those whose license to use. A name that
// ends in `.txt` is a file in texts/, on code that isn't from an npm package.
// Packages that BUNDLER_CODE matches must be here, even if there is nothing else
// in them.
//
// Each entry is for one version. For another, look again: at what the package's
// `devDependencies` are for, and at links and names in its code, and in the
// original code that its `.map` files have.
const BUNDLED_IN = {
  '@chevrotain/utils@13.2.0': ['bluebird@3.7.2'],
  // Its parsers have the runtime of the generator that made them.
  'mermaid@12.3.0': ['entity-decode@2.0.1', 'jison@0.4.18', 'mermaid.txt'],
  '@mermaid-js/parser@2.0.1': [],
  '@upsetjs/venn.js@2.0.0': ['fmin@0.0.4'],
  'cose-base@1.0.3': [],
  'cose-base@2.2.0': [],
  // Its event object is based on jQuery's.
  'cytoscape@3.35.0': ['cytoscape.txt', 'gl-matrix@3.4.3', 'heap@0.2.7', 'jquery@3.7.1', 'lodash@4.17.21'],
  'cytoscape-cose-bilkent@4.1.0': [],
  'cytoscape-fcose@2.2.0': [],
  // d3-sankey's. The UI only has its `max`, `min` and `sum`.
  'd3-array@2.12.1': [],
  'd3-array@3.2.5': ['internmap@2.0.3'],
  // See also texts/elkjs.txt.
  'elkjs@0.12.1': ['web-worker@1.4.1'],
  'entities@9.0.0': ['he@1.2.0'],
  'js-yaml@4.3.2': [],
  'katex@0.18.10': ['katex.txt'],
  'khroma@2.1.0': ['khroma.txt'],
  'layout-base@1.0.2': ['layout-base.txt'],
  'layout-base@2.0.1': ['jamajs.txt', 'layout-base.txt'],
  'roughjs@4.6.6': [
    'hachure-fill@0.5.2',
    'path-data-parser@0.1.0',
    'points-on-curve@0.2.0',
    'points-on-path@0.2.1',
  ],
  'svelte@5.58.0': ['is-promise@4.0.0'],
  'vfile@6.0.3': ['vfile.txt'],
  'vscode-uri@3.1.0': ['path-browserify@1.0.1'],
};
const BUNDLER_CODE =
  /getDefaultExportFromCjs|commonjsGlobal|__webpack_require__|webpackUniversalModuleDefinition|Cannot find module '"\+|Generated by CoffeeScript|__commonJS\(|^var \w+;\(\(\)=>\{/;

// A package that declares a dependency, but doesn't import it, may contain it.
// Only files of this size are likely to: a bundle, not a single module.
const BUNDLE_SIZE = 20_000;
// Packages and dependencies for which that isn't so.
const NOT_CONTAINED = new Set([
  // Only types.
  '@codemirror/lang-javascript @codemirror/lint',
  '@mermaid-js/parser @chevrotain/types',
  'chevrotain @chevrotain/types',
  // For parts of dagre-d3-es that the UI doesn't use.
  'dagre-d3-es d3',
  // The command lines of js-yaml and KaTeX.
  'js-yaml argparse',
  'katex commander',
  // Its language server, which Mermaid's parser doesn't include.
  'langium vscode-languageserver',
  // Names for numbers, which are only in development builds.
  'mdast-util-from-markdown micromark-util-symbol',
  'micromark-extension-gfm-autolink-literal micromark-util-symbol',
  'micromark-extension-gfm-table micromark-util-symbol',
]);
// Svelte's dependencies are those of its compiler. Its runtime isn't bundled.
const NOT_BUNDLES = new Set(['svelte']);

// Fonts and images of the UI. These are verso's own. One from elsewhere needs
// its notice.
const OWN_ASSETS = new Set(['public/favicon.svg', 'src/assets/verso-mark.svg', 'src/assets/verso-mark-small.svg']);
const ASSET = /\.(svg|png|jpe?g|gif|webp|avif|ico|woff2?|ttf|otf|eot|mp3|mp4|wasm)$/i;

// How a stylesheet names another: `@import "…"`, `@import url(…)`, and in CSS
// modules, `composes: … from "…"` and `@value … from "…"`.
const CSS_IMPORT =
  /@import\s+(?:url\(\s*["']?|["'])([^"')\s]+)|(?:\bcomposes\s*:|@value\s)[^;}]*?\bfrom\s+["']([^"']+)/g;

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

const checksum = (text) => createHash('sha256').update(text).digest('hex').slice(0, 16);

// Lines that differ between copies of the same license: its name, and whose
// copyright it is.
const TITLE =
  /^[^\p{L}\p{N}]*((the )?(mit|isc|(\d-clause )?bsd( \d-clause)?|apache)( licen[cs]e)?[^\p{L}\p{N}]*((mit|isc)[^\p{L}\p{N}]*)?|all rights reserved[^\p{L}\p{N}]*)$/iu;

// The words in lower case that copyright lines can have, some of them names. A
// line with another one, or with one of TERMS, may say more than whose copyright
// it is, for example what the code may be used for.
const COPYRIGHT_WORDS = new Set(
  `affiliates al and as authors by contributors copyright developers et file in listed of other
  others owner present project the name yyyy
  axum bluss de humantime iamkun kel quininer rusqlite scopeguard steffengy van`.split(/\s+/),
);
const TERMS =
  /(?<!\b[A-Z])[.;:]\s+(?!and |inc\b)\w|\b(for|only|us(e[ds]?|ing)|may|must|shall|not?|terms|notice|under|see|(un)?licen[cs]\w*|permi\w+|\w*commercial\w*|prohibit\w*|redistribut\w*|restrict\w*|proprietary|evaluation|exclusive\w*|confidential|eula)\b/i;

function isCopyrightLine(line) {
  line = line.replace(/\ball rights reserved\b/i, '');
  if (!/^\W*(Copyright|COPYRIGHT|\([Cc]\) \d{4})\b/.test(line)) return false;
  if (TERMS.test(line) || NOT_PERMISSIVE.test(line) || /(?!\p{Script=Latin})\p{L}/u.test(line)) return false;
  const words = line.split(/\s+/).map((w) => w.replace(/^[^\p{L}\p{N}]+|[^\p{L}\p{N}]+$/gu, ''));
  return words.every((w) => !/^\p{Ll}{2,}$/u.test(w) || COPYRIGHT_WORDS.has(w));
}

/** The checksum of a license text's words, without lines that only have a title or a copyright. */
function termsChecksum(text) {
  const terms = clean(text).split('\n').filter((line) => !TITLE.test(line) && !isCopyrightLine(line));
  return checksum(terms.join(' ').toLowerCase().replace(/[^\p{L}\p{N}]+/gu, ' ').trim());
}

/** Whether someone has read this text. `what` names it in the message if not. */
function wasRead(what, text) {
  const sum = termsChecksum(text);
  if (Object.hasOwn(READ_TEXTS, sum)) return true;
  problem(
    `${what} isn't one of the license texts that were read. Read all of it. If it asks for nothing but its ` +
      `notice, add ${sum} to READ_TEXTS in generate.mjs; otherwise ask a maintainer.`,
  );
  return false;
}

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

/** Whether a group of `Notices` applies to a package. */
const names = (group, id) => group.labels.has(id) || [...group.labels].some((l) => l.startsWith(`${id} (`));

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
    const group = this.groups.get(key) ?? { license, about, text, words: words(text), labels: new Set() };
    if (!names(group, id)) group.labels.add(label);
    this.groups.set(key, group);
  }

  /** Whether `text` is there as a license. If so, it now names this package too. */
  addToLicense({ name, version }, text) {
    const id = `${name} ${version}`;
    const group = [...this.groups.values()].find((g) => g.license && g.words === words(text));
    if (group && !names(group, id)) group.labels.add(id);
    return Boolean(group);
  }

  licensesOf({ name, version }) {
    return [...(this.packages.get(`${name} ${version}`) ?? [])];
  }

  /** All that is there for a package, as `words`. */
  wordsFor({ name, version }) {
    const own = [...this.groups.values()].filter((g) => names(g, `${name} ${version}`));
    return own.map((g) => g.words).join('\n');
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

/** What the list `BUNDLED_IN` or `PORTS` has for a package, if it is for this version. */
function reviewed(listName, list, { name, version }) {
  const id = `${name}@${version}`;
  if (Object.hasOwn(list, id)) return list[id];
  if (Object.keys(list).some((spec) => spec.startsWith(`${name}@`))) {
    problem(
      `${name} ${version} isn't the version that was looked at. Check which code from elsewhere this one ` +
        `contains (${listName} in generate.mjs says how), and update its entry there.`,
    );
  }
  return [];
}

/** What a file in texts/ says about code from elsewhere in a package. */
const elsewhere = ({ name, version }, file) => ({ name, version, about: 'Code from elsewhere in', text: readText(file) });

const listings = new Map();

/** The files under `dir`, relative to it, without those of nested packages. */
function filesIn(dir) {
  if (!listings.has(dir)) {
    const files = fs
      .readdirSync(dir, { recursive: true, withFileTypes: true })
      .filter((f) => f.isFile())
      .map((f) => path.relative(dir, path.join(f.parentPath, f.name)).replaceAll(path.sep, '/'))
      .filter((f) => !/(^|\/)node_modules\//.test(f));
    listings.set(dir, files.sort(compare));
  }
  return listings.get(dir);
}

const SOURCE_CODE = /\.([cm]?[jt]sx?|rs|py|sh|c|cc|cpp|h|inl|inc|s|asm|pl|map)$/i;
const LICENSE_FILE = /licen[cs]e|copying|notice|copyright|patents|eula|third.?party/i;
const TEMPLATE = /<(year|owner|copyright holders?)>/i;

// How files are named for a license, besides `LICENSE`, such as LICENSE-MIT.
const FILE_NAMES = {
  apache: /Apache-2\.0/,
  'apache-2.0': /Apache-2\.0/,
  'apache-2.0_with_llvm-exception': /LLVM-exception/,
  boost: /BSL-1\.0/,
  bsd: /BSD/,
  cc0: /CC0/,
  isc: /\bISC\b/,
  mit: /\bMIT\b/,
  mpl: /MPL-2\.0/,
  unlicense: /Unlicense/,
  zlib: /zlib/i,
};

/** What matches the license that a file is named for, if its whole name says so. */
function namedFor(file) {
  const name = file.toLowerCase().replace(/\.(md|txt)$/, '').replace(/^licen[cs]e[-_.]|[-_.]licen[cs]e$/, '');
  return Object.hasOwn(FILE_NAMES, name) ? FILE_NAMES[name] : undefined;
}

/** Whether a file is for a license that a package offers, but that isn't the one used. */
function isUnusedOffer(file, declared = '', used) {
  const license = namedFor(file);
  if (!license || !/\bOR\b|\//.test(declared)) return false;
  return license.test(declared) && !used.some((u) => license.test(u));
}

/**
 * Adds the license files of a package other than its license. Call this when the
 * licenses of all packages have been added.
 */
function addLicenseFiles(notices, { name, version, declared }, dir, files) {
  for (const file of files) {
    const base = path.posix.basename(file);
    if (SOURCE_CODE.test(file) || !(LICENSE_FILE.test(base) || /(^|\/)licen[cs]es\//i.test(file))) continue;
    const text = fs.readFileSync(path.join(dir, file), 'utf8');
    const key = `${name} ${file}`;
    const sum = checksum(text);
    if (Object.hasOwn(LICENSE_FILES, key)) {
      const [reviewed, license] = LICENSE_FILES[key];
      if (reviewed !== sum) problem(`${key} (version ${version}) changed. Check its entry in LICENSE_FILES in generate.mjs; its checksum is ${sum}.`);
      else if (license) notices.add({ name, version, license, text });
      continue;
    }
    if (isUnusedOffer(file, declared, notices.licensesOf({ name, version }))) continue;
    if (notices.addToLicense({ name, version }, text)) continue;
    // Another license or a notice, or a file that says which licenses apply. If it
    // shouldn't be in the notices, or not like this, it goes into LICENSE_FILES.
    if (wasRead(`${key} (version ${version}; ${sum} in LICENSE_FILES)`, text)) notices.add({ name, version, about: `${file} of`, text });
  }
}

// Comments worth keeping. In npm packages that includes any mention of a
// license, as minifying removes the comments. For crates, whose documentation
// has many of those, it is only copyright lines.
const COPYRIGHT_LINE =
  /copyright:? +(\(c\)|[©ⓒ]|\d{4}|(by )?the [\w-]+ (developers|authors|contributors|project))|\(c\) \d{4}/i;
const LICENSE_MENTION = /copyright|\(c\) \d{4}|@license|\b(MIT|BSD|ISC) licen[cs]e|licen[cs]ed under/i;

const PERMISSION = /permission is hereby granted|permission to use, copy|redistribution and use/i;

/** The comments in source code, without comment signs. Joins runs of `//` lines. */
function commentsIn(source) {
  const blocks = [...source.matchAll(/\/\*[^]*?\*\//g)].map(([c]) =>
    c.replace(/^\/\*+!?|\*+\/$/g, '').replace(/^[ \t]*\*+ ?/gm, ''),
  );
  const lines = [...source.matchAll(/(?:^[ \t]*\/\/.*(?:\n|$))+/gm)].map(([c]) => c.replace(/^[ \t]*\/\/[/!]? ?/gm, ''));
  return [...blocks, ...lines].map(clean);
}

/** The copyright notices and licenses in the comments of a package's source code. */
class SourceComments {
  licenses = new Map();
  others = new Set();

  constructor({ name, version }, pattern) {
    Object.assign(this, { name, version, pattern });
  }

  add(file, source) {
    for (const comment of commentsIn(source)) {
      const key = `${this.name} ${file}`;
      if (NOT_PERMISSIVE.test(comment) && !OFFERS_PERMISSIVE.test(words(comment)) && !MENTIONS.has(key)) {
        problem(`${key} mentions a license that isn't permissive. Read it, then add it to MENTIONS in generate.mjs.`);
      }
      const start = comment.search(PERMISSION);
      if (start >= 0) {
        // Many files have the same license, with other copyright lines.
        const license = comment.slice(start);
        const entry = this.licenses.get(words(license)) ?? { license, copyright: new Set() };
        this.licenses.set(words(license), entry);
        for (const line of comment.slice(0, start).split('\n')) if (line.trim()) entry.copyright.add(line.trim());
      } else if (this.pattern.test(comment)) {
        this.others.add(comment);
      }
    }
  }

  /** Call this when the license files have been added. */
  addTo(notices) {
    const entry = { name: this.name, version: this.version, about: 'Comments in the source code of' };
    const known = notices.wordsFor(this);
    for (const { license, copyright } of this.licenses.values()) {
      const text = `${[...copyright].sort(compare).join('\n')}\n\n${license}`;
      if (!known.includes(words(text))) notices.add({ ...entry, text });
    }
    const others = [...this.others].filter((c) => !known.includes(words(c))).sort(compare);
    if (others.length) notices.add({ ...entry, text: others.join('\n\n') });
  }
}

// --- Rust crates ---

async function rustCrates() {
  const manifest = 'crates/verso-cli/Cargo.toml';
  const version = await runAsync('cargo', ['about', '--version']).catch(() => 'no cargo-about');
  if (version.trim() !== `cargo-about ${CARGO_ABOUT}`) {
    throw new Error(
      `this needs cargo-about ${CARGO_ABOUT}, and found ${version.trim()}. ` +
        `Run: cargo install --locked cargo-about@${CARGO_ABOUT} --features cli`,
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
  const config = fs.readFileSync(ABOUT_TOML, 'utf8');
  for (const [, name] of config.matchAll(/^\[([\w-]+)\.clarify\]/gm)) {
    const declared = [...new Set(report.crates.filter((c) => c.package.name === name).map((c) => c.package.license))];
    if (declared.some((license) => license !== CLARIFIED[name])) {
      problem(
        `${name} declares ${declared.join(' and ') || 'no license'}, and CLARIFIED in generate.mjs has ${CLARIFIED[name] ?? 'no entry for it'}. ` +
          `Check its \`clarify\` entry in scripts/notices/about.toml, then update CLARIFIED.`,
      );
    }
  }
  const targets = config.match(/^targets = \[([^\]]*)\]/m)[1].match(/[\w-]+/g);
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
  const own = ['verso-cli', 'verso-api', 'verso-core'];
  const inBinary = (crate) => !own.includes(crate.name) && linked.has(`${crate.name} ${crate.version}`);

  const notices = new Notices();
  const crates = report.crates
    .map((c) => c.package)
    .filter(inBinary)
    .sort((a, b) => compare(`${a.name} ${a.version}`, `${b.name} ${b.version}`));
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
  for (let { crate, text, source_path, ids } of files.values()) {
    const license = [...ids].sort(compare).join(' AND ');
    if (!source_path) {
      // cargo-about has its own text of the license here, as it didn't recognize the
      // crate's. It doesn't see files with names like `license-mit`, in lower case.
      const dir = path.dirname(crate.manifest_path);
      const file = filesIn(dir).find((f) => namedFor(f)?.test(license));
      if (file) [source_path, text] = [file, fs.readFileSync(path.join(dir, file), 'utf8')];
    }
    const entry = { name: crate.name, version: crate.version, declared: crate.license };
    if (NO_TEXT_USE_APACHE.includes(crate.name)) {
      if (!apache) problem(`${crate.name}: no plain Apache-2.0 text to use`);
      else if (source_path) problem(`${crate.name} has a license text now; remove it from NO_TEXT_USE_APACHE`);
      else if (!/Apache-2\.0/.test(crate.license)) problem(`${crate.name} no longer offers Apache-2.0`);
      else notices.add({ ...entry, license: 'Apache-2.0', text: apache });
    } else if (TEMPLATE.test(text)) {
      problem(
        `${crate.name} ${crate.version}: no ${license} text in the package. ` +
          `Find it in ${crate.repository}, and add a \`clarify\` entry to scripts/notices/about.toml.`,
      );
    } else {
      // From source code, this is a comment and the code after it.
      if (!SOURCE_CODE.test(source_path ?? '')) wasRead(`The ${license} text of ${crate.name} ${crate.version}`, text);
      notices.add({ ...entry, license, text });
    }
  }

  for (const crate of crates) {
    const dir = path.dirname(crate.manifest_path);
    const files = filesIn(dir);
    addLicenseFiles(notices, { name: crate.name, version: crate.version, declared: crate.license }, dir, files);
    for (const file of reviewed('PORTS', PORTS, crate)) notices.add(elsewhere(crate, file));
    const comments = new SourceComments(crate, COPYRIGHT_LINE);
    for (const file of files) {
      if (!/\.(rs|c|cc|cpp|h|inl|inc|s|asm|pl)$/i.test(file)) continue;
      if (/^(tests?|benches|examples|fuzz)\//.test(file)) continue;
      comments.add(file, fs.readFileSync(path.join(dir, file), 'utf8'));
    }
    comments.addTo(notices);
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

function addNpmPackage(notices, { name, version, license: declared, text }) {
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
  if (!text || TEMPLATE.test(text)) {
    return problem(`${id}: no license text. Add one with an entry in NPM_PACKAGES in generate.mjs.`);
  }
  if (!known?.text && !known?.preface) wasRead(`The ${license} text of ${id}`, text);
  if (known?.preface) text = `${readText(known.preface)}\n\n${clean(text)}`;
  notices.add({ name, version, declared, license, text });
}

/** The directory of the package in node_modules that has a module. */
const packageDir = (id) => id.match(/^.*\/node_modules\/(?:@[^/]+\/)?[^/]+/)?.[0];

const readPackage = (dir) => JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8'));

/** The file with a package's own license. */
const licenseFile = (dir) => filesIn(dir).find((f) => /^(licen[cs]e|copying)[^/]*$/i.test(f) && !SOURCE_CODE.test(f));

function licenseText(dir) {
  const file = licenseFile(dir);
  return file && fs.readFileSync(path.join(dir, file), 'utf8');
}

/** The stylesheets that a stylesheet, or the `<style>` of a component, names. */
function stylesheetImports(file) {
  const source = fs.readFileSync(file, 'utf8');
  const blocks = [...source.matchAll(/<style[^>]*>([^]*?)<\/style>/g)].map((m) => m[1]);
  const styles = /\.(svelte|html)$/.test(file) ? blocks : [source];
  return styles.flatMap((css) => [...css.replace(/\/\*[^]*?\*\//g, '').matchAll(CSS_IMPORT)].map((m) => m[1] ?? m[2]));
}

async function npmPackages() {
  // Vite reports the packages it bundles, with their license texts.
  const { build } = await import(pathToFileURL(path.join(UI, 'node_modules/vite/dist/node/index.js')));
  const result = await build({
    root: UI,
    configFile: path.join(UI, 'vite.config.ts'),
    logLevel: 'error',
    // Without inlining, each file that isn't a script or stylesheet is in the output.
    build: { write: false, sourcemap: false, assetsInlineLimit: 0, license: { fileName: 'licenses.json' } },
  });
  const output = [result].flat().flatMap((r) => r.output);
  const assets = [...filesIn(path.join(UI, 'public')).map((f) => `public/${f}`)];
  assets.push(...filesIn(path.join(UI, 'src')).filter((f) => ASSET.test(f)).map((f) => `src/${f}`));
  assets.push(...output.map((o) => o.fileName).filter((f) => ASSET.test(f)));
  for (const { fileName, code, source } of output) {
    if (/data:(font|application\/[\w.-]*font)/i.test(code ?? String(source))) assets.push(`a font inside ${fileName}`);
  }
  for (const asset of assets.filter((a) => !OWN_ASSETS.has(a))) {
    problem(`${asset} is in the UI. If it is verso's own, add it to OWN_ASSETS in generate.mjs; otherwise add its notice.`);
  }
  const report = JSON.parse(output.find((o) => o.fileName === 'licenses.json').source);

  // Vite builds web workers apart, and says nothing of the packages in them.
  const apart = output.filter((o) => o.type === 'asset').map((o) => o.fileName);
  apart.push(...output.flatMap((o) => o.moduleIds ?? []).filter((id) => /[?&](shared)?worker\b/.test(id)));
  for (const file of apart.filter((f) => !ASSET.test(f) && !/^(index\.html|licenses\.json)$|\.css$/.test(f))) {
    problem(
      `${path.relative(UI, path.resolve(UI, file))} was built apart from the rest of the UI, like a web worker. Vite's ` +
        `report doesn't have the packages in it, so change npmPackages in generate.mjs to find them.`,
    );
  }

  const modules = [...new Set(output.flatMap((o) => o.moduleIds ?? []))].map((id) => id.replace(/[?#].*$/, ''));
  // Nor does it have the packages that a stylesheet imports.
  const styles = filesIn(UI).filter((f) => /^index\.html$|^src\/.*\.(css|scss|sass|less|svelte|html)$/.test(f));
  const sheets = new Set(styles.map((f) => path.join(UI, f)));
  for (const id of modules) if (packageDir(id) && /\.(css|scss|sass|less)$/.test(id)) sheets.add(id);
  for (const file of sheets) {
    for (const from of stylesheetImports(file)) {
      if (/^(https?:)?\/\//.test(from)) continue;
      const target = from.startsWith('/') ? path.join(UI, from) : path.resolve(path.dirname(file), from);
      if (/^[./]/.test(from) && packageDir(target) === packageDir(file)) {
        if (fs.existsSync(target)) sheets.add(target);
        continue;
      }
      problem(
        `${path.relative(UI, file)} imports ${from}. If that is a package, import it in a script instead, as Vite's ` +
          `report leaves it out here. If it is verso's own file, start its path with \`./\`.`,
      );
    }
  }

  const dirs = new Map();
  for (const dir of new Set(modules.map(packageDir).filter(Boolean))) {
    const { name, version } = readPackage(dir);
    dirs.set(`${name} ${version}`, dir);
  }

  const notices = new Notices();
  const packages = [];
  const add = (npmPackage) => {
    packages.push(npmPackage);
    addNpmPackage(notices, npmPackage);
  };
  for (const { name, version, identifier, text } of report) {
    const dir = dirs.get(`${name} ${version}`);
    if (!dir) problem(`${name} ${version}: can't find its directory`);
    else add({ name, version, license: identifier, text, dir });
  }

  for (const id of dirs.keys()) {
    if (!report.some((p) => `${p.name} ${p.version}` === id)) problem(`${id} is in the UI, but not in Vite's license report`);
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
    const { name, version, license } = readPackage(dir);
    add({ name, version, license, text, dir });
  }

  const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'verso-notices-'));
  try {
    const { comments, texts } = await findBundled(modules, temp, add);
    for (const text of texts) notices.add(text);
    const byId = (a, b) => compare(`${a.name} ${a.version}`, `${b.name} ${b.version}`);
    for (const { name, version, license, dir } of packages.sort(byId)) {
      const own = licenseFile(dir);
      const files = filesIn(dir).filter((f) => f !== own);
      addLicenseFiles(notices, { name, version, declared: license }, dir, files);
    }
    for (const own of comments.sort(byId)) own.addTo(notices);
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
  return notices;
}

/**
 * Some packages contain others that they were built with, which Vite can't see.
 * Finds those in the modules of the UI, passes them to `add`, and returns the
 * comments of all modules, and the texts that BUNDLED_IN names.
 *
 * Bundlers leave a comment with the path of each module, and pnpm's paths have
 * the version: `// ../../node_modules/.pnpm/js-yaml@4.3.2/node_modules/js-yaml/…`.
 * Those that don't are in BUNDLED_IN. The packages aren't in ui/node_modules, so
 * they are downloaded from the registry, into `temp`.
 */
async function findBundled(modules, temp, add) {
  const packages = new Map(); // `name version` => what its modules have
  const bundled = new Map(); // `name@version` => its files that are used
  const texts = [];
  const need = (spec, ...files) => {
    if (!bundled.has(spec)) bundled.set(spec, new Set());
    files.forEach((f) => bundled.get(spec).add(f));
  };

  const addModule = ({ name, version, dependencies = {} }, file, source) => {
    const id = `${name} ${version}`;
    if (!packages.has(id)) {
      const comments = new SourceComments({ name, version }, LICENSE_MENTION);
      packages.set(id, { name, dependencies, comments, imports: new Set(), isBundle: false });
      for (const spec of reviewed('BUNDLED_IN', BUNDLED_IN, { name, version })) {
        if (spec.endsWith('.txt')) texts.push(elsewhere({ name, version }, spec));
        else need(spec);
      }
    }
    const found = packages.get(id);
    found.comments.add(file, source);
    found.isBundle ||= source.length >= BUNDLE_SIZE;
    for (const [, from] of source.matchAll(/(?:\bfrom|\bimport|\brequire\()\s*["']((?:@[^/"']+\/)?[^/"']+)/g)) found.imports.add(from);
    for (const [, module] of source.matchAll(/^\s*\/\/\s*(?:#region\s+)?(\S*node_modules\/\S+)$/gm)) {
      const dir = packageDir(`/${module}`);
      const inner = dir.split('/node_modules/').pop();
      const store = `/${module}`.match(/\/node_modules\/\.pnpm\/([^/]+)\/node_modules\//)?.[1] ?? '';
      const prefix = `${inner.replace('/', '+')}@`;
      const release = store.startsWith(prefix) && store.slice(prefix.length).match(/^\d+\.\d+\.\d+[^_(]*/)?.[0];
      if (release) need(`${inner}@${release}`, `/${module}`.slice(dir.length + 1));
      else problem(`${id} ${file} contains ${module}, of an unknown version`);
    }
    if (BUNDLER_CODE.test(source) && !Object.keys(BUNDLED_IN).some((spec) => spec.startsWith(`${name}@`))) {
      problem(`${id} ${file} may contain other packages. Find out which, and add them to BUNDLED_IN in generate.mjs.`);
    }
  };

  for (const id of modules) {
    const dir = packageDir(id);
    if (dir) addModule(readPackage(dir), id.slice(dir.length + 1), fs.readFileSync(id, 'utf8'));
  }

  // The downloaded packages can contain others in turn, or more files of these.
  const dirs = new Map();
  const read = new Set();
  for (;;) {
    const specs = [...bundled.keys()].filter((spec) => !dirs.has(spec)).sort(compare);
    if (specs.length) {
      // `npm pack` only downloads: it runs none of the packages' scripts.
      const args = ['pack', '--json', '--ignore-scripts', '--pack-destination', temp, ...specs];
      for (const { filename } of Object.values(JSON.parse(await runAsync('npm', args, { cwd: temp })))) {
        const dir = path.join(temp, String(dirs.size));
        fs.mkdirSync(dir);
        run('tar', ['-xzf', path.join(temp, filename), '-C', dir, '--strip-components=1']);
        const { name, version, license } = readPackage(dir);
        dirs.set(`${name}@${version}`, dir);
        add({ name, version, license, text: licenseText(dir), dir });
      }
      const missing = specs.filter((spec) => !dirs.has(spec));
      if (missing.length) throw new Error(`npm didn't download ${missing.join(', ')}`);
    }
    const unread = [...bundled].flatMap(([spec, files]) => [...files].map((f) => [spec, f])).filter((k) => !read.has(k.join(' ')));
    if (!unread.length) break;
    for (const [spec, file] of unread) {
      read.add(`${spec} ${file}`);
      const dir = dirs.get(spec);
      if (filesIn(dir).includes(file)) addModule(readPackage(dir), file, fs.readFileSync(path.join(dir, file), 'utf8'));
      else problem(`${spec} has no ${file}`);
    }
  }

  const inUi = new Set([...packages.values()].map((p) => p.name));
  for (const spec of bundled.keys()) inUi.add(spec.slice(0, spec.lastIndexOf('@')));
  for (const [id, { name, dependencies, imports, isBundle }] of packages) {
    if (!isBundle || NOT_BUNDLES.has(name)) continue;
    for (const dependency of Object.keys(dependencies)) {
      if (inUi.has(dependency) || imports.has(dependency) || /^@types\//.test(dependency) || NOT_CONTAINED.has(`${name} ${dependency}`)) continue;
      problem(
        `${id} depends on ${dependency}, but doesn't import it. If its code contains it, add it to BUNDLED_IN ` +
          `in generate.mjs; otherwise to NOT_CONTAINED.`,
      );
    }
  }
  return { comments: [...packages.values()].map((p) => p.comments), texts };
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

This covers verso's releases, and builds for macOS, Linux and Windows (64-bit,
with MSVC) with the versions in verso's Cargo.lock. \`cargo install\` only uses
those versions with \`--locked\`. Without it, a build can contain other versions of
the Rust crates, or other crates.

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
