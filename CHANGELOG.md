# Changelog

All notable changes to Askane are documented in this file.
Versioning follows `0.<minor>.<patch>` milestones with zero external Cargo dependencies (`Cargo.lock` contains only `askane`).

## [0.21.0] - 2026-12-15

### Added
- **OS-level Worker Isolation (`--os-sandbox`)**: runs script execution inside an OS-hardened child worker (`src/platform/os_sandbox.rs`) using Windows Low Integrity (`S-1-16-4096`) Restricted Tokens + nested Job Objects (`KILL_ON_JOB_CLOSE`), and Linux `PR_SET_NO_NEW_PRIVS` + `RLIMIT_*` / Unix resource hardening. Cannot be combined with `--unsafe`.
- **WinHTTP DNS Rebinding & IP Pinning (`src/modules/http.rs`)**: resolves target hosts via `getaddrinfo`, enforces SSRF IP validation on every redirect hop, disables proxies (`WINHTTP_ACCESS_TYPE_NO_PROXY`), pins the validated socket IP when connecting, and sends the validated DNS hostname in `Host` / SNI.
- **Handle-based OS Filesystem Verification (`src/platform/os_fs.rs`, `src/modules/fs.rs`)**: opens verified file handles (`open_verified_read` / atomic `create_new` writes) and validates opened file descriptors against symlink / NTFS reparse-point substitution after opening to reduce TOCTOU exposure.
- **Software 3D Triangle Rasterizer (`src/raster.rs`, `src/modules/mesh.rs`, `src/modules/gfx.rs`)**: `#![forbid(unsafe_code)]` software triangle rasterizer layered on `0.20` `Surface`, `DepthBuffer` (NDC `[0, 1]` RH reverse-Z clear `1.0`), and `MeshData`:
  - `mesh.create(opts)` for procedural/indexed `MeshData` handles
  - `gfx.triangle(...)`, `gfx.triangle_shaded(...)`, `gfx.draw_mesh(...)`, `gfx.clear_depth()` with RH view-frustum clipping, backface culling, perspective-correct Z/UV interpolation, top-left fill rule, and flat/directional Lambertian shading.
- **TrueType (`.ttf`) Font Rasterizer (`src/font_ttf.rs`, `src/font_atlas.rs`, `src/modules/gfx.rs`)**: `#![forbid(unsafe_code)]` zero-crate SFNT parser (`cmap` Format 4/12, `kern` Format 0, simple & compound glyphs `depth <= 8`) and 4x4 supersampled Bezier rasterizer integrated via `gfx.font_load_ttf(path)`. Hinting bytecode (`fpgm`, `prep`, `cvt `, `glyf` instructions) is intentionally never executed; enforced `16 MiB` limit and `BudgetCore` tracking.
- **Opt-in Compressed Audio Decoders (`src/media/audio/{flac,mp3,ogg,compressed}.rs`, `src/modules/audio.rs`)**: pure-Rust zero-`unsafe` decoders for **FLAC**, **MP3** (MPEG-1/2 Layer III), and **Ogg Vorbis I** (`audio.load(src, #{ compressed: true })`), resampled to `48_000` Hz stereo and governed by `BudgetCore`.
- **Release Optimization & Fuzzing**: enabled `lto = "thin"` and `codegen-units = 1` in `[profile.release]`, added iterative container `Drop` in `value.rs`, added grammar & bytecode fuzz corpus tests, and gated `bench/run_bench.ps1` with minimum score/size/startup thresholds.

### Changed (Breaking & Compatibility Notes)
- **`read_line()` EOF behavior**: now returns `unit` (`()`) on EOF instead of `""`, allowing scripts to distinguish empty lines (`""`) from end-of-file (`unit`), matching `read_line_opt()`.
- **`term.*` ANSI output**: `term.red`, `term.green`, `term.yellow`, `term.cyan`, and `term.bold` automatically suppress ANSI escape codes when stdout is not a TTY (as well as when `NO_COLOR` is set).
- **Compressed Audio Opt-in & Determinism**: `FLAC`/`MP3`/`OGG` decoding in `audio.load` requires explicit `#{ compressed: true }` (or `allow_compressed: true`) and is rejected under `--deterministic` with `E_AUDIO_NONDET`.
- **Registry Sync**: 63 modules and 737 documented symbols in `src/registry.rs`, verified via `askane modules --markdown --check`.

### Platform Support Matrix
| Feature | Windows (x64) | Linux (x64) | macOS | Headless / CI |
| --- | --- | --- | --- | --- |
| Core VM, compiler, `.askc`, `ASKANE-PAK`, `lsp`, `fmt` | Full | Full | Full | Full |
| Software `gfx` / `mesh` / `ttf` / `audio` mixer | Win32 DIB / `waveOut` | X11 (`UnixStream`) / ALSA (`libasound.so.2`) | Null / headless (`ui`/`input` unavailable) | `gfx.headless(...)` & `NullSink` |
| HTTPS (`http`) | WinHTTP (TLS 1.2+, IP-pinned) | `libssl.so` (`dlopen`, SNI/IP-checked) | Blocked (`E_BACKEND_UNAVAILABLE`) | N/A |
| OS Sandbox (`--os-sandbox`) | Low Integrity Restricted Token + Job Object | `no_new_privs` + `RLIMIT_*` | Best-effort child isolation | Tested |
| Desktop `ui` / `input` / `dialog` / `mem` / `--gui` | Full Win32 | Partial (`dialog`/`ui`/`input` error cleanly) | Clipboard (`pbcopy`/`pbpaste`) only | Headless `ui` test state |

## [0.20.1] - 2026-12-09
- **Security Hardening (`SEC-01..SEC-36`)**: blocked NTFS junction & symlink escapes (`fs`, `archive`, `bundle`, `bytecode`), `__askcache__` sandbox tampering, strict `BundleMode::Hermetic`, closure policy capture + dedicated opcodes (`Op::CheckNeeds`, `Op::CloseResource`, `Op::SleepChecked`), SSRF private-IP/redirect filtering, Win32 CWD `.bat`/`.cmd` hijacking prevention, `CREATE_SUSPENDED` Job Object binding, opaque handles, and unsafe FFI fixes across `gui.rs`/`audio_backend.rs`/`mem.rs`/`gfx.rs`/`ui.rs`.
- **Zero-Panic & Bounds**: fixed panics in `toml.parse`, `signal.set`, `collections.priority_queue`, `math.clamp`, `audio.render_offline`, `buffer.copy_from`, `gltf`/`obj`/`tiled`/`terrain`/`postfx`/`jpeg`, plus pre-allocation `BudgetCore` checks.
- **HAL, Registry & Scripting DX**: fixed Linux X11 `gfx.text()`, `WM_DELETE_WINDOW`, macOS `pbpaste` deadlock; synced all 731 `FN_DOCS` signatures and arity checks; added UTF-8 BOM skipping, `eprint`/`eprintln`, `-- <args>`, `sys.exit([code])`, `http.request`, and `regex.captures`.

## [0.20.0] - 2026-11-28
- **Media Engine, 3D Assets, HAL, Packaging & LSP**: 16-byte packed `Value`, `TypedBuffer`, `BudgetCore`, `.askc v2`, `Surface`/`DepthBuffer`/`Camera2D`/`geom`, PNG/BMP/TGA/QOI/GIF/JPEG codecs, multi-channel `audio` mixer & `render_offline`, Tiled `.tmj`/`.tmx`, `.r16` terrain, `.obj`/`.gltf`/`.glb` meshes, lighting/postfx/particles/nav/scene, cross-platform HAL (`dl.rs`, raw X11, OpenSSL, ALSA), `ASKANE-PAK` bundler, and `askane lsp`.

## [0.19.0] - 2026-11-18
- Content-hashed `.askc` bytecode cache (`--no-cache`, `askane clean`), streaming & directory `fs` ops, `askane fmt --diff`/`--stdin`, `askane test --filter`, sprite sheet helpers, and cross-platform `gfx.headless`.

## [0.11.0 - 0.18.0]
- Core bytecode VM, granular capability sandbox (`default-deny`), `struct`/`set`/`bytes`, pipelines (`|>`, `|?>`, `|*>`, `|>=`, `_`), `needs`/`sandbox`/`with`/`defer`, `crypto`/`kv`/`net`/`ws`, cooperative `task`/`channel`, `signal`/`spec`, structured diagnostics (`E...`/`W...`), and Askane Studio v2.
