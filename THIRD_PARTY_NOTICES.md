# Third-Party Notices

This repository (`agy-ptc`) is licensed under the MIT License (see [LICENSE](LICENSE)).
It distributes and builds against the following third-party components.

## Bundled Node.js Runtime Dependencies

The following packages are bundled into `plugin/bin/agy-ptc-runtime.cjs` by `runtime/build.cjs`
(versions and licenses verified from `runtime/package-lock.json` and the installed package license files).

| Package | Version | License | Copyright Notice |
| --- | --- | --- | --- |
| `cross-spawn` | `7.1.2` | MIT | Copyright (c) 2018 Made With MOXY Lda \<hello@moxy.studio\> |
| `which` | `2.0.2` | ISC | Copyright (c) Isaac Z. Schlueter and Contributors |
| `isexe` | `2.0.0` | ISC | Copyright (c) Isaac Z. Schlueter and Contributors |
| `path-key` | `3.1.1` | MIT | Copyright (c) Sindre Sorhus \<sindresorhus@gmail.com\> (sindresorhus.com) |
| `shebang-command` | `2.0.0` | MIT | Copyright (c) Kevin Mårtensson \<kevinmartensson@gmail.com\> (github.com/kevva) |
| `shebang-regex` | `3.0.0` | MIT | Copyright (c) Sindre Sorhus \<sindresorhus@gmail.com\> (sindresorhus.com) |

### Build-Time Only (Not Bundled)

| Package | Version | License |
| --- | --- | --- |
| `esbuild` | `0.28.2` | MIT |

## Rust Binary Direct Dependencies

The following crates are linked into `agy-ptc.exe` (versions and SPDX license expressions
verified from `Cargo.lock` and `cargo metadata --locked`).

| Crate | Version | License | Repository |
| --- | --- | --- | --- |
| `rmcp` | `3.13.0` | `Apache-2.0` | https://github.com/modelcontextprotocol/rust-sdk/ |
| `tokio` | `1.54.1` | `MIT` | https://github.com/tokio-rs/tokio |
| `serde_json` | `1.0.157` | `MIT OR Apache-2.0` | https://github.com/serde-rs/json |
| `windows-sys` | `0.61.2` | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs |
| `encoding_rs` | `0.8.44` | `(Apache-2.0 OR MIT) AND BSD-3-Clause` | https://github.com/hsivonen/encoding_rs |

For full license texts of transitive Rust dependencies, run `cargo metadata --locked` or inspect
the respective upstream repositories.

## License Texts

### MIT License

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and
associated documentation files (the "Software"), to deal in the Software without restriction,
including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do
so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or
substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT
NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT
OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

### ISC License

Permission to use, copy, modify, and/or distribute this software for any purpose with or without
fee is hereby granted, provided that the above copyright notice and this permission notice appear in
all copies.

THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES WITH REGARD TO THIS
SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE
AUTHOR BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE
OF THIS SOFTWARE.

### Apache-2.0 and BSD-3-Clause

Components licensed under `Apache-2.0` or `BSD-3-Clause` (including `rmcp` and parts of
`encoding_rs`) are distributed under their standard license terms. Copies are available at:

- Apache License 2.0: https://www.apache.org/licenses/LICENSE-2.0
- BSD 3-Clause License: https://opensource.org/licenses/BSD-3-Clause
