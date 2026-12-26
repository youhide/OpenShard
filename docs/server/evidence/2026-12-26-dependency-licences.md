# Dependency licence audit and release notices

The workspace remains dual-licensed as MIT OR Apache-2.0. The audit at commit
`b9525d737231733599c814b7b8c11c2baec1a784` used
`cargo metadata --locked --format-version 1`: 43 workspace members, 521
external package IDs, 564 total. Every resolved external package declares an
SPDX expression. This supersedes the old dependency list in the
[August audit](2026-08-24-the-licensing-audit.md); no Deno or cooked-waker
appears in the current resolution.

## What the gate checks

`cargo-deny` 0.22.3 checks the locked graph at all workspace roots, including
platform-specific, dev and build dependencies. Its allow list in
[`deny.toml`](../../../deny.toml) permits the permissive licences actually
needed by this graph: MIT, Apache-2.0, BSD-2-Clause, BSD-3-Clause, BSL-1.0, ISC,
Unicode-3.0 and Zlib. An OR expression can be satisfied by a single allowed
alternative; an AND expression requires every clause. No broad copyleft or
font-licence permission is implied.

Two existing client dependencies require narrow exceptions:

- Rodio's decoder, Symphonia and its nine resolved companion crates, are
  individually locked at 0.5.5 under MPL-2.0. The Mozilla Public License
  addresses covered source files rather than relicensing an entire larger
  work. If the client is distributed, actually supply the MPL notices and
  access to the corresponding covered source, including any modifications,
  in accordance with sections 3.2 and 3.3 of
  [MPL 2.0](https://www.mozilla.org/en-US/MPL/2.0/).
- `epaint_default_fonts` 0.36.1 declares
  `(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0`. Its crate package
  contains the font assets and notices in `fonts/OFL.txt`, `fonts/UFL.txt`,
  `fonts/Hack-Regular.txt` and `fonts/emoji-icon-font-mit-license.txt`.
  Retain the relevant copyright and licence texts, keep the fonts under
  their own terms, and respect modification/name restrictions if altered.

Each exception is constrained to the observed package name and exact version.
This is not approval to add other MPL or font-licensed dependencies, nor to
distribute the client without separate review. The tag release currently
builds only `openshard-server`; neither exception group appears in that graph.

## Server notices

The pinned cargo-about 0.9.3 produces a target-specific inventory, including
build dependencies but excluding dev-only packages. The generator uses
the server manifest and the locked graph. Its supported targets are Linux
x86-64 and Windows x86-64; the client-only exceptions are deliberately absent
from its accepted licences. Run from the repository root (with cargo-about
0.9.3 installed):

```sh
cargo deny --locked check licenses
python3 tools/server_notices.py --target x86_64-unknown-linux-gnu --output /tmp/THIRD-PARTY-NOTICES.txt
python3 tools/server_notices.py --target x86_64-pc-windows-msvc --output /tmp/THIRD-PARTY-NOTICES.txt
```

The generator retains actual packaged notices instead of blindly emitting
cargo-about's generic MIT placeholder: libm 0.2.16, siphasher 1.0.3, whoami
2.1.3, windows-link 0.2.1 and windows-sys 0.61.2 have reviewed fallback files.
An unexpected external fallback fails rather than silently inventing an
attribution. The source files in the bundled SQLite amalgamation dedicate
SQLite to the public domain; its Rust wrapper is licensed separately.
Source notices, coverage and ordering are checked by CI. The two independently
generated files were byte-identical on repeated runs (137 external Linux
and 138 external Windows package IDs). These are reviewable notices for the
Rust dependency graph, not a legal opinion or an audit of every system library,
native SDK, asset or separately licensed source included in a binary.

Before distribution, include the relevant target's notice file alongside
`LICENSE-MIT` and `LICENSE-APACHE`. The existing release workflow has not
been changed: packaging the verified notices across all platforms still
requires the decision described below.

### macOS SDK uncertainty

The server's `whoami` dependency pulls in `objc2-system-configuration` and
`objc2-core-foundation` 0.3.2 on macOS. Their package metadata offers Zlib,
Apache-2.0 or MIT, but the exact upstream revision recorded by those packages,
[7b1abfd's LICENSE.md](https://github.com/madsmtm/objc2/blob/7b1abfd750a2cacaea71d6a56ecfb83cb7de560b/LICENSE.md),
explicitly raises uncertainty over the distribution of crates derived from
Apple SDK headers under Xcode's licence. The upstream notice is not included
in those crate archives; cargo-about fell back to a generic MIT text for both.
The SPDX gate therefore passes but cannot answer the SDK question. Review the
applicable Xcode terms and appropriate notices before approving automated Mac
release packaging; do not treat this gate as clearance. The generator
intentionally does not accept Mac targets while that review is outstanding.

References: [cargo-deny licence configuration](https://embarkstudios.github.io/cargo-deny/checks/licenses/cfg.html),
[cargo-about configuration](https://embarkstudios.github.io/cargo-about/cli/generate/config.html)
and [generator output](https://embarkstudios.github.io/cargo-about/cli/generate/output.html).
