+++
title = "Language Packs"
weight = 25
[extra]
group = "Guides"
+++

# Language packs

The `index` tool reads a file's structure with a tree-sitter grammar. Maki
compiles in grammars for Bash, C, C#, C++, Go, Java, JavaScript, JSON, Lua,
Markdown, PHP, Python, Rust, TOML, TypeScript, and YAML. The built-in
`languages` plugin adds Bazel, Clojure, Containerfile, CSS, Dart, Elixir,
Gleam, HCL, HTML, Kotlin, Make, Nix, Ruby, Scala, SQL, Swift, V, and Zig as
Wasm grammars, each loaded the first time index needs it.

A language pack adds one more language without a rebuild: a grammar compiled
to Wasm, an index spec that says what to show, and a few lines of Lua that
connect them. A pack is an ordinary [Lua package](/docs/packages/), so you
install, pin, and update it the same way.

[`plugins/languages`](https://github.com/tontinton/maki/tree/main/plugins/languages)
is built the same way and makes a full example. A built-in plugin keeps its
entry point in `init.lua` and its modules at its root, and a package uses
`plugin/<name>.lua` and `lua/`. To copy it, move `init.lua` to
`plugin/languages.lua` and `languages/` to `lua/languages/`, and keep
`parser/` where it is. Name the package something other than `languages`, and
ask for `run` and `fs_read`.

While the built-in `languages` plugin is on, its grammars load in place of
yours. Turn it off with `plugins = { languages = { enabled = false } }` in
[`maki.setup`](/docs/configuration/#plugins), or give your grammars other
names.

## Layout

```text
maki-haskell/
├── plugin.toml              # asks for run and fs_read
├── plugin/haskell.lua       # the index.languages layer
├── lua/haskell/spec.lua     # the index spec
└── parser/haskell.wasm      # built with tree-sitter build --wasm
```

Every plugin keeps its grammars in `parser/`, named `<lang>.wasm` or
`<lang>.wasm.zst`, like the `parser/` directories Neovim finds on its
runtimepath. That is where `add("haskell")` looks.

## Trust model

A grammar is native code. tree-sitter runs its lexer and scanner inside Wasm,
so a memory bug there only fails the parse. But tree-sitter's own C code
trusts the parse tables the grammar hands it, so a broken or hostile grammar
can crash maki or read its memory. This is why a grammar from a pack needs
`run`. Install a language pack only from a source you would let run commands
on your machine.

## Example: Haskell

Maki does not ship a Haskell grammar, so without a pack `index` reports `.hs`
files as an unsupported file type.

`plugin.toml` asks for `run`, which loading the grammar needs, and for
`fs_read`, which the `index.languages` slot needs from every layer:

```toml
[permissions]
run = true
fs_read = true
```

`plugin/haskell.lua` keeps what the layers below answer and adds its own
entry for `.hs` files:

```lua
maki.api.set_slot("index.languages", function(prev, file)
  local specs, err = prev(file)
  specs = specs or { err }
  if file.ext == "hs" then
    local ok, add_err = maki.treesitter.language.add("haskell")
    table.insert(specs, ok and require("haskell.spec") or add_err)
  end
  return specs
end)
```

[`add`](/docs/lua-api/#maki-treesitter-language-add) runs on the first `.hs`
file, so a session that never indexes one pays nothing. The first load
compiles the grammar to machine code, which can take several seconds for a
large grammar, and `add` yields while it does. Called at the top level of the
plugin, it would hold up the plugin's load. Maki caches the compiled code on
disk, so later sessions load it fast.

When `add` fails, its error goes in the list in place of the spec. Index shows
it only when no other entry can index the file.

`lua/haskell/spec.lua` lists the module name, imports, type signatures, and
type declarations:

```lua
return function(_U)
  return {
    version = 1,
    parser = "haskell",
    import_separator = ".",
    scopes = { imports = true, declarations = true },
    query = [[
      (header module: (_) @name) @definition.module
      (import module: (_) @path) @import
      (signature) @name @definition.function
      (data_type "data" @context name: (_) @name) @definition.type
      (newtype "newtype" @context name: (_) @name) @definition.type
      (class "class" @context name: (_) @name) @definition.class
    ]],
  }
end
```

The Haskell grammar puts imports and declarations under `imports` and
`declarations` nodes, and `scopes` makes their children count as top level.
Run `tree-sitter parse` on a sample file to see the node and field names of
your grammar.

## Adding a grammar

`maki.treesitter.language.add(lang)` looks for the grammar of `lang` in this
order:

1. A compiled-in grammar, or a name already added in this session. `add`
   returns `true` at once, without yielding, so this works anywhere.
2. `parser/<lang>.wasm`, then `parser/<lang>.wasm.zst`, in each enabled
   built-in plugin, in load order.
3. The same files in each package that holds `run`, in load order.

When only packages without `run` ship the grammar, `add` returns `nil` and an
error that names the package and the permission to grant. When nothing ships
it, `add` returns `nil` and "language not found".

`add(lang, { path = "/abs/path/lang.wasm" })` loads that one file. The calling
plugin needs `run`, or `add` raises a permission error before it touches the
file. It refuses a compiled-in name, and a name that an enabled built-in
plugin ships. To use your own grammar under such a name, turn that plugin off.

Both forms take `symbol_name` for a module whose language function is not
`tree_sitter_<lang>`.

A name stays bound to the first grammar that loads under it, until
[`/reload`](/docs/commands/) starts a fresh plugin host. After a reload, a
fixed grammar file takes effect, a disabled plugin frees its names, and a
removed pack is gone. A failed `add` binds nothing, so you can fix the file
and add it again.

The user's `init.lua` runs before the built-in plugins register their
grammars. A name its top level adds from a path stays bound to that file, and
a top-level `add("html")` there answers "language not found".

## The index.languages slot

Index asks the `index.languages` [slot](/docs/hooks/#plugin-slots) which specs
can index a file. A layer is `function(prev, file)`:

| Argument | Meaning |
|----------|---------|
| `prev` | The layer below. Call it with `(file)` to get its answer. |
| `file.path` | The path index was given. |
| `file.name` | The file name, like `Main.hs` or `Makefile`. |
| `file.ext` | The text after the last dot, without the dot. `nil` when there is none. |

A layer answers with a list. Each item is one of:

| Item | Meaning |
|------|---------|
| A spec table | A spec with the fields below. |
| A factory | `function(U)` that returns a spec. Index calls it once, keeps the spec, and freezes it. Hand out the same function every time, like the one `require` returns. |
| A string | An error. It loses its turn, and index shows it only when nothing else works. |

Every layer returns a new list on each call, so a layer may add to the list
from `prev` in place. An empty list means "unsupported file type". `prev` can
also return `nil` and an error, so start from `specs or { err }` as the
Haskell layer does. A layer that does not call `prev` takes the file over.

### Spec fields (version 1)

| Field | Type | Required | Meaning |
|-------|------|----------|---------|
| `version` | number | yes | Always `1`. |
| `parser` | string | yes | Language name, compiled in or passed to `add`. |
| `query` | string | unless `extract` | A tree-sitter query using the capture names below. |
| `import_separator` | string | unless `extract` | Splits and joins import paths, like `"."` or `"::"`. |
| `extract` | function | no | `(source, root, parser)` returns the skeleton text, or `nil` and an error to lose its turn. Replaces the query. |
| `scopes` | table | no | Node kinds whose children count as top level, like `{ declarations = true }`. |
| `shown_attrs` | list | no | Words. An attribute containing one shows above an entry whose pattern sets `attributes`. |
| `import_paths` | function | no | `(text)` returns a list of paths, each a list of segments. |
| `is_test_node` | function | no | `(node, source, attrs)` returns true for a test, which folds into the `tests:` line. |
| `validate_root` | function | no | `(root)` returns an error string to reject the tree. |
| `summaries` | table | no | Capture name to `(node, source)` function that words that piece of a line. |

Index skips a spec with the wrong `version` or a field of the wrong type, and
reports why when no other spec works.

### Helpers (U, version 1)

A factory gets `U`, the frozen helpers that index's own specs use. A plugin's
`require` finds only its own modules and the shared `lib` ones, so `U` is how
a pack reaches index's code. Version 1 of the spec includes these:

| Field | Meaning |
|-------|---------|
| `SECTION` | Section ids for `new_entry`: `Import`, `Module`, `Constant`, `Type`, `Trait`, `Impl`, `Function`, `Class`, `Macro`, and the rest index uses. |
| `FIELD_TRUNCATE_THRESHOLD` | How many members show before the rest fold, `8`. |
| `get_text(node, source)` | The node's text. |
| `line_start(node)`, `line_end(node)` | The node's first and last line, from 1. |
| `find_child(node, kind)` | The first child of that kind, or `nil`. |
| `compact_ws(s)` | `s` with each run of whitespace as one space. |
| `truncate(s, max)` | `s` cut to `max` characters, marked `[truncated]`. |
| `truncated_msg(total)` | The line that says how many members were folded. |
| `format_range(s, e)` | A line range like `[3-9]`. |
| `ranged(text, range)` | A member line that shows its range. |
| `new_entry(section, node, text)` | A skeleton entry. |
| `new_import_entry(node, paths, keyword)` | An import entry. |
| `simple_import(node, source, prefixes, sep)` | An import entry for a plain import statement. |
| `expand_import(text, sep)` | Flat paths from a grouped import like `std::{fs, net::{TcpStream}}`. |
| `format_skeleton(entries, test_lines, module_doc, import_sep)` | The skeleton text, for an `extract` that builds entries itself. |

### Capture names

The query matches only declarations at the top level of the file and of each
`scopes` node.

| Capture | Marks |
|---------|-------|
| `@definition.<kind>` | A declaration. `function`, `routine`, `method`, `impl`, `type`, `trait`, `class`, `constant`, `module`, and `macro` pick its section. |
| `@definition.method`, `.field`, `.variant` | A member, as a line under the `type`, `trait`, `impl`, `class`, or `routine` around it. |
| `@definition.group` | A part of a container, whose name and a dot go in front of the members inside it. |
| `@name` | The name, as a piece of the line. |
| `@context` | Any other piece of the line. Pieces appear in source order. |
| `@context.short` | A piece cut to 60 characters. |
| `@context.trailing` | A piece that goes at the end of the line. |
| `@start` | A node whose first line starts the entry's line range. |
| `@import` | An import. `@path` marks each path in it, `@path.prefix` what every path starts with, and `@import.keyword` the kind of import. |
| `@doc`, `@doc.module` | A doc comment, or the module's own. |
| `@attribute` | An attribute in front of a declaration. |

Any other capture only serves a predicate. A pattern can set these with
`#set!`: `prefix` and `suffix` (text around the line), `spaced` (a space between
pieces that touch), `short` (the cut length for `@context.short`), `kept` (show
this field past the first 8), `ranged` (show a member's line range), and
`attributes` (show `shown_attrs` above the entry).

The built-in specs in
[`plugins/index/lang/`](https://github.com/tontinton/maki/tree/main/plugins/index/lang)
and
[`plugins/languages/languages/`](https://github.com/tontinton/maki/tree/main/plugins/languages/languages)
are the best reference. Each one is a function of `U` that returns a spec.
Index and the `languages` plugin set `version` and `parser` outside their spec
files, so yours must set both.

### Sharing an extension

Two languages can claim one extension, like C and Objective-C for `.h`. Each
layer appends its entry to the list from `prev`, as the Haskell layer does.

Index tries the entries in order. For each one it builds the spec, checks it,
parses, compiles the query, and extracts. The first entry that gets through
on a tree with no syntax errors wins. If none does, index uses the first that
got through at all. When every entry fails, index reports all their errors in
list order.

## Building the grammar

```sh
git clone https://github.com/tree-sitter/tree-sitter-haskell
cd tree-sitter-haskell
tree-sitter build --wasm -o haskell.wasm
```

The tree-sitter CLI 0.26 or newer downloads the wasi-sdk toolchain itself.
Maki accepts grammar ABI versions 13 to 15. If your CLI generates a newer ABI,
run `tree-sitter generate --abi 15` before you build.

`zstd -19 haskell.wasm` gives `haskell.wasm.zst`, which keeps a pack small.
The
[`build.sh`](https://github.com/tontinton/maki/blob/main/plugins/languages/build.sh)
of the `languages` plugin builds its grammars this way from pinned crates.io
sources.

`add` refuses a grammar when:

- The file does not end in `.wasm` or `.wasm.zst`, or is not a regular file.
- The file, or the module inside a `.zst`, is larger than 128 MiB.
- The module lacks the `dylink.0` section that `tree-sitter build --wasm`
  writes, or asks for more than 128 MiB of memory or a table of more than
  65536 entries.
- The module has no language function to use. With `symbol_name`, that is
  `tree_sitter_<symbol_name>`. Without it, `add` uses `tree_sitter_<name>`,
  or the module's only `tree_sitter_*` language export when that is missing.
  Pass `symbol_name` for a module that exports several languages.
- The module imports `tree_sitter_debug_message`, because its output would
  land in the terminal. Remove debug printing from the scanner before you
  build.
- The language name or symbol uses anything other than ASCII letters, digits,
  and `_`.

## Permissions

| Action | Needs |
|--------|-------|
| `add` by name, for a grammar an enabled built-in plugin ships | nothing |
| `add` by name, for a grammar a package ships | `run` in that package |
| `add` with a path | `run` in the calling plugin |
| Layering `index.languages` | `fs_read`. Without it, maki skips the layer. |

## When things fail

| Situation | What happens |
|-----------|--------------|
| `add` refuses the file, as listed above | `add` returns `nil` and an error. A fixed file loads on the next `add`. |
| The grammar fails to load: bad module, missing language function, unsupported ABI | `add` returns `nil` and an error. The same file and symbol fail the same way until maki restarts. A changed file tries again. |
| Maki could not start a load, like a failed thread spawn | `add` returns `nil` and an error, and the next `add` tries again. |
| A load takes longer than 60 seconds | `add` fails. A slow first compile keeps going in the background, so a later `add` succeeds. A load that never ends makes every later `add` fail at once. |
| The name is already bound to another file | `add` fails until `/reload`. |
| The host has no Wasm engine | `add` fails with "Wasm grammars are unavailable on this host". |
| The scanner traps or needs more than 128 MiB of memory | That parse fails and the entry loses its turn. The next parse tries again. |
| A parse takes longer than 10 seconds | Maki cancels it and that parse fails. The grammar stays usable. |
| The scanner hangs and never returns to tree-sitter | That parse fails after 10 seconds. Later parses with that grammar fail at once with "still busy", until the scanner returns. |
| A layer throws | Maki skips that layer, and the chain carries on. |

Maki cannot stop a scanner that never returns. It keeps one thread busy until
maki exits.

## Compiled code cache

Maki stores compiled grammars in the `wasmtime` directory under its cache
directory: `~/.cache/maki/wasmtime` on Linux and macOS, and
`%LOCALAPPDATA%\maki\wasmtime` on Windows (see the
[directory layout](/docs/configuration/#directory-layout)). Each maki version
adds its own entries, and wasmtime trims the directory once it passes 512 MiB.
It is safe to delete. The next load compiles again.

On a CPU that wasmtime cannot compile for, it runs grammars in Pulley, its
portable interpreter, which is slower.

## Beyond index

After `add`, a pack grammar works with
[`maki.treesitter.get_parser`](/docs/lua-api/#maki-treesitter-get_parser) and
queries like a compiled-in one. `add("kotlin")` before `get_parser` makes the
Kotlin grammar of the `languages` plugin usable outside index. A Wasm
[`parser:parse()`](/docs/lua-api/#LanguageTree-parse) yields, so call it where
Lua can wait. Compiled-in grammars parse anywhere.
[`maki.ui.input_rules`](/docs/lua-api/#maki-ui-input_rules) takes compiled-in
grammars only.
