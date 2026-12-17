# Askane Language Specification (v0.21.0)

## 1. Types
- `int`: 64-bit signed integer (`42`, `-7`)
- `float`: 64-bit IEEE-754 floating point (`3.14`)
- `bool`: `true`, `false`
- `str`: UTF-8 string (`"hello"`, raw `r"C:\path"`, multiline `"""..."""`)
- `bytes`: immutable copy-on-write byte buffer (`b"hi"`, `br"\x00"`, `rb"raw"`)
- `list`: mutable dynamic array (`[1, 2, 3]`)
- `dict`: mutable string-keyed map (`#{ name: "Askane", hp: 100 }`)
- `set`: mutable deduplicated hash set (`set([1, 2, 3])`)
- `struct`: named record type with typed defaults, methods (`self`), and copy-update (`Player { hp: 80, ..p1 }`)
- `vec2`: lightweight stack 2D float vector (`geom.vec2(x, y)`)
- `range`: lazy integer sequence (`range(10)`, `range(1, 10)`)
- `fn`: closure or native function
- `module`: built-in or imported `.ask` namespace
- `unit`: empty / null-like value (`unit`, `()`)
- Runtime typed resources & media handles: `Buffer`, `Image`, `Texture`, `Atlas`, `Mesh`, `Sound`, `Music`, `Voice`, `Bus`, `KvStore`, `TcpListener`, `TcpStream`, `UdpSocket`, `WsListener`, `WsConn`, `Channel`, `TaskHandle`, `Signal`.

Truthiness: `false`, `unit`, `0`, `0.0`, `NaN`, `""`, `b""`, `[]`, `#{}` and empty `set()` are falsy; all other values are truthy.

## 2. Variables, Structs & Destructuring
```askane
let x = 10;
let [a, b] = [1, 2];
let #{ name, hp } = #{ name: "Hero", hp: 100 };

struct Player {
    name,
    hp = 100,
    fn take_hit(self, dmg) { self.hp -= dmg; self.hp }
}
let p1 = Player { name: "Askane" };
let p2 = Player { hp: 80, ..p1 };
```
- Dict literals accept reserved keywords as unquoted keys (`#{ loop: true, match: 1 }`).
- Compound assignments: `+=`, `-=`, `*=`, `/=` (supported on variables, list indices, dict keys, and struct fields).

## 3. Strings, Bytes & Interpolation
- Leading UTF-8 BOM (`\u{FEFF}`) at file start is ignored automatically.
- Standard strings support escapes (`\n`, `\r`, `\t`, `\"`, `\\`, `\xHH`), `${expr}` interpolation, and `${expr=}` debug interpolation.
- Tagged templates invoke handlers directly: `log"..."`, `sql"..."`.
- Raw strings `r"..."` disable escape processing and interpolation; `"""..."""` preserves multiline newlines.
- `bytes` literals: `b"abc\x00"` and raw `br"..."` / `rb"..."`.
- Indexing (`s[i]`), slicing (`s[0..3]`, `s[1..=3]`), and `len(s)` operate on Unicode scalar values for `str` and raw bytes for `bytes`.

## 4. Operators & Precedence (lowest to highest)
1. Assignment: `=`, `+=`, `-=`, `*=`, `/=`
2. Null-coalescing: `??` and inline error fallback `recover => expr`
3. Logical OR: `||`
4. Logical AND: `&&`
5. Equality: `==`, `!=`
6. Comparison & membership (chainable `0 <= x <= 10`): `<`, `<=`, `>`, `>=`, `in`, `not in`
7. Pipelines: `|>` (`x |> f(a)`), short-circuit `|?>`, elementwise `|*>`, in-place `|>=`, placeholder `_`
8. Addition / Subtraction: `+`, `-`
9. Multiplication / Division / Modulo: `*`, `/`, `%`
10. Unary: `-`, `!`, `throw`
11. Postfix: `call()`, named calls `f(name: v)`, `index[i]`, `slice[a..b]`, `obj.attr`, `obj?.attr`

## 5. Control Flow, RAII & Testing
Blocks `{ ... }`, `if / else`, `match`, `try / catch`, and `recover` are expressions that evaluate to their tail expression (or `unit` if ending with `;`).

```askane
let label = match score {
    0..50 => "fail",
    50..80 => "ok",
    n if n >= 80 => "great: ${n}",
    _ => "other",
};

let safe = try {
    10 / 0
} catch err {
    0
};
let quick = { int("nope") } recover => -1;
```

- Loops: `while cond { ... }`, `loop { ... }`, `for x in seq { ... }`, `for k, v in dict_or_pairs { ... }` with `break` and `continue`.
- List comprehensions: `[x * x for x in range(1, 10) if x % 2 == 0]`.
- RAII & timers: `with expr as name { ... }`, `defer { ... }`, duration literals (`16ms`, `2s`), `after <dur> { ... }`, `every <dur> { ... }`, `on change(sig) { ... }`.
- Embedded test blocks (executed by `askane test`): `spec "description" { ... }`.

## 6. Functions & Closures
```askane
fn greet(name, prefix = "Hi") { "${prefix}, ${name}" }
fn sum_all(first, *rest) { first + sum(rest) }
let sq = |n| n * n;
let forty_two = || 42;
```
Functions capture outer lexical variables by upvalue (closures). Inside `sandbox(...) { ... }`, newly created closures capture the active attenuated policy (`captured_policy`).

## 7. Modules, Keywords & Imports
<!-- askane:syntax-keywords:begin -->
- Reserved keywords (24): `let`, `fn`, `struct`, `if`, `else`, `match`, `while`, `loop`, `for`, `in`, `import`, `from`, `pub`, `as`, `return`, `break`, `continue`, `try`, `catch`, `throw`, `recover`, `true`, `false`, `unit`
- Contextual keywords (9): `needs`, `defer`, `every`, `on`, `change`, `spec`, `sandbox`, `with`, `after`
<!-- askane:syntax-keywords:end -->
<!-- askane:syntax-modules:begin -->
- Built-in modules (63, via `import <name>;` or `import <name> as alias;`): `archive`, `assets`, `audio`, `base64`, `binary`, `buffer`, `bytes`, `channel`, `cli`, `clipboard`, `collections`, `compress`, `crypto`, `csv`, `cubemap`, `datetime`, `dialog`, `diff`, `fs`, `geom`, `gfx`, `glob`, `hash`, `hex`, `html`, `http`, `image`, `ini`, `input`, `json`, `kv`, `lighting`, `log`, `math`, `mem`, `mesh`, `nav`, `net`, `os`, `particles`, `path`, `postfx`, `pprint`, `process`, `procgen`, `random`, `regex`, `scene`, `signal`, `strings`, `sys`, `task`, `term`, `terrain`, `test`, `tiled`, `time`, `toml`, `ui`, `url`, `uuid`, `ws`, `xml`.
<!-- askane:syntax-modules:end -->
- File imports & packages: `import "./helper.ask" as helper;`, `import pkg;`, `from "./mod.ask" import sym as alias;` (`pkg/mod.ask` directory packages; `pub` controls exports). Imported modules inherit caller permissions without privilege escalation.

## 8. Security & Resource Policy
By default scripts run in sandbox mode:
- `fs` is restricted to the script directory (`..`, ADS, device names, UNC/mixed slashes, `.ask`/`.askc`/`.askas`/`.askpak` writes, `__askcache__` access, and symlinks/NTFS reparse points are blocked).
- Packaged `ASKANE-PAK` bundles default to `--bundle-mode=hermetic` VFS isolation and verify an EOF SHA-256 hash (`--bundle-mode=overlay` opts into disk overrides).
- Static `needs <cap>;` contracts check required privileges up front; `sandbox(...) { ... }` strictly narrows permissions inside nested scopes.
- `http`, `net`, `ws`, `audio` mixer, `sys.env`, `clipboard`, `input`, `process`, and `mem` are denied unless enabled (`--allow-net`, `--allow-read`, `--allow-write`, `--allow-audio`, `--allow-env`, `--allow-args`, `--allow-clipboard`, `--allow-input`, `--allow-exec`, or `--unsafe`). Explicitly passing `-- <script args...>` enables `sys.args()`/`os.args()` for those args, `sys.exit([code])` unwinds cleanly in CLI scripts, and `--os-sandbox` isolates execution in a hardened worker process (Windows Low Integrity / Linux `no_new_privs`). Under `--allow-net`, SSRF checks block loopback/private/link-local IPs unless explicitly allowlisted by IP.
- `read_line()` returns `unit` (`()`) at EOF; `term.*` disables ANSI styling automatically when stdout is not a TTY; compressed audio decoding (`FLAC`/`MP3`/`OGG`) requires `audio.load(src, #{ compressed: true })` and is blocked under `--deterministic` (`E_AUDIO_NONDET`).
- Default sandbox limits: 10,000,000 instructions (`--max-steps=N`), 30,000 ms wall-clock deadline (`--timeout=MS`), and metered allocations (`--max-mem=MB`).
