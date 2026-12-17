# Askane Source Code Tour

Askane compiles `.ask` scripts through a clean 4-stage pipeline inside a single zero-crate Rust binary. Click any file below to jump straight to its implementation.

## Core Compiler, VM, HAL & Tooling

| File | Role |
| --- | --- |
| [main.rs](main.rs) | CLI frontend (`run`, `check`, `test`, `fmt`, `init`, `setup`, `info`, `doctor`, `modules`, `bundle`, `lsp`, `clean`, `permissions`, `--os-sandbox`, REPL) |
| [lexer.rs](lexer.rs) | Tokenizer with UTF-8 BOM skip, line/column spans, strings, raw/bytes literals, comments |
| [ast.rs](ast.rs) | Abstract Syntax Tree nodes (expressions, statements, patterns, `struct`, `spec` blocks) |
| [parser.rs](parser.rs) | Recursive-descent parser, precedence, error recovery, pipelines (`\|>`, `\|?>`, `\|*>`, `\|>=`) |
| [compiler.rs](compiler.rs) | AST-to-bytecode compiler, local slots, upvalues, loops, `match` jumps |
| [bytecode.rs](bytecode.rs) | Opcode definitions, `FunctionProto`, `.askc v2` SHA-256 disk cache, abstract stack/try `verify_proto` |
| [value.rs](value.rs) | 16-byte packed runtime values, collections, structs, bound methods, iterative `Drop` |
| [vm.rs](vm.rs) | Fast stack VM (`execute_fast_inner`), `BudgetCore` metering, SSRF/path capability checks |
| [buffer.rs](buffer.rs) & [budget.rs](budget.rs) | Safe copy-on-write `TypedBuffer` (`u8`/`i32`/`u32`/`f32`) and atomic `BudgetCore` |
| [bundle.rs](bundle.rs) & [asset_audit.rs](asset_audit.rs) | `ASKANE-PAK` single-file bundler/VFS (`hermetic`/`overlay`) and static asset audit |
| [registry.rs](registry.rs) & [lsp.rs](lsp.rs) | Single-source docs/signature registry and stdio JSON-RPC Language Server |
| [diag.rs](diag.rs) | Structured diagnostics (`E...` / `W...`), `did you mean`, JSON output, `--explain` |
| [platform/](platform/mod.rs), [media/](media/mod.rs), [scene/](scene/mod.rs) | Cross-platform Win32/X11/OpenSSL/ALSA HAL, OS hardening (`os_fs.rs`, `os_sandbox.rs`), pure-Rust image/audio codecs (`WAV`/`ADPCM`/`FLAC`/`MP3`/`OGG`), maps/terrain/meshes |
| [raster.rs](raster.rs) & [font_ttf.rs](font_ttf.rs) | `#![forbid(unsafe_code)]` software 3D triangle rasterizer (`mesh.create`, `gfx.triangle*`, `gfx.draw_mesh`) and TrueType `.ttf` parser/rasterizer |
| [gui.rs](gui.rs) | Askane Studio v2 (Windows Win32 editor, project tree, tabs, Job Object runner) |
| [setup.rs](setup.rs) | Windows User `PATH` & `.ask` Explorer association installer (`askane setup`) |

## Standard Library (`63` Built-in Modules)

- Registry & exports: [modules/mod.rs](modules/mod.rs) and [registry.rs](registry.rs)
- Runtime & concurrency: [sys.rs](modules/sys.rs), [os.rs](modules/os.rs), [task.rs](modules/task.rs) (`task` + `channel`), [signal.rs](modules/signal.rs), [time.rs](modules/time.rs), [datetime.rs](modules/datetime.rs), [cli.rs](modules/cli.rs), [process.rs](modules/process.rs), [mem.rs](modules/mem.rs)
- Filesystem & packages: [fs.rs](modules/fs.rs), [path.rs](modules/path.rs), [glob.rs](modules/glob.rs), [kv.rs](modules/kv.rs), [compress.rs](modules/compress.rs), [archive.rs](modules/archive.rs), [assets.rs](modules/assets.rs)
- Data, text & binary: [strings.rs](modules/strings.rs), [regex.rs](modules/regex.rs), [bytes.rs](modules/bytes.rs), [buffer.rs](modules/buffer.rs), [binary.rs](modules/binary.rs), [base64.rs](modules/base64.rs), [hex.rs](modules/hex.rs), [json.rs](modules/json.rs), [csv.rs](modules/csv.rs), [ini.rs](modules/ini.rs), [toml.rs](modules/toml.rs), [html.rs](modules/html.rs), [xml.rs](modules/xml.rs), [url.rs](modules/url.rs), [uuid.rs](modules/uuid.rs)
- Math, geometry & collections: [math.rs](modules/math.rs), [geom.rs](modules/geom.rs), [collections.rs](modules/collections.rs), [random.rs](modules/random.rs), [hash.rs](modules/hash.rs), [crypto.rs](modules/crypto.rs), [diff.rs](modules/diff.rs), [pprint.rs](modules/pprint.rs), [log.rs](modules/log.rs), [test.rs](modules/test.rs), [term.rs](modules/term.rs)
- Networking, UI, media & scene: [http.rs](modules/http.rs), [net.rs](modules/net.rs), [ws.rs](modules/ws.rs), [gfx.rs](modules/gfx.rs), [ui.rs](modules/ui.rs), [input.rs](modules/input.rs), [image.rs](modules/image.rs), [audio.rs](modules/audio.rs), [procgen.rs](modules/procgen.rs), [tiled.rs](modules/tiled.rs), [terrain.rs](modules/terrain.rs), [mesh.rs](modules/mesh.rs), [cubemap.rs](modules/cubemap.rs), [lighting.rs](modules/lighting.rs), [postfx.rs](modules/postfx.rs), [particles.rs](modules/particles.rs), [nav.rs](modules/nav.rs), [scene.rs](modules/scene.rs), [clipboard.rs](modules/clipboard.rs), [dialog.rs](modules/dialog.rs)
