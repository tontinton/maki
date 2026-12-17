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
Wasm grammars.

A language pack adds another language without rebuilding maki. It is an
ordinary [Lua package](/docs/packages/), so you install, pin, and update it
like any other:

```text
maki-haskell/
├── plugin.toml              # asks for run and fs_read
├── plugin/haskell.lua       # layers the index.languages slot
├── lua/haskell/spec.lua     # the index spec: what index shows
└── parser/haskell.wasm      # built with tree-sitter build --wasm
```

Keep grammars in `parser/`, named `<lang>.wasm` or `<lang>.wasm.zst`. That is
where `maki.treesitter.language.add("<lang>")` looks for them.

## Example: Haskell

Without a pack, index reports `.hs` files as an unsupported file type.

`plugin.toml` asks for `run` to load the grammar, and for `fs_read`, which
every `index.languages` layer needs:

```toml
[permissions]
run = true
fs_read = true
```

`plugin/haskell.lua` keeps the answer of the layers below and adds an entry
for `.hs` files:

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

[`add`](/docs/lua-api/#maki-treesitter-language-add) runs when the first `.hs`
file comes up. The first load compiles the grammar to machine code, which can
take several seconds, and `add` yields while it does. At the top level of the
plugin it would hold up the plugin's load. Maki caches the compiled code on
disk, so later sessions load it fast. The `add` reference covers the lookup
order, `symbol_name`, loading from a path, and the names you cannot replace.

If `add` fails, its error goes in the list in place of the spec. Index shows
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
`declarations` nodes. `scopes` makes their children count as top level. Run
`tree-sitter parse` on a sample file to see the node and field names of your
grammar.

After you change the grammar or the spec, run [`/reload`](/docs/commands/).
It starts a fresh plugin host, which loads both again.

## Starting from the languages plugin

[`plugins/languages`](https://github.com/tontinton/maki/tree/main/plugins/languages)
is a complete pack for 18 languages. A built-in plugin keeps its entry point in
`init.lua` and its modules at its root. A package uses `plugin/<name>.lua` and
`lua/`. To copy it, move `init.lua` to `plugin/languages.lua` and `languages/`
to `lua/languages/`, and leave `parser/` where it is. Name the package
something other than `languages`, and ask for `run` and `fs_read`.

While the built-in `languages` plugin is enabled, it owns the names it ships.
`add` by name finds its grammars first, and `add` with a path refuses those
names. Turn it off with
`plugins = { languages = { enabled = false } }` in
[`maki.setup`](/docs/configuration/#plugins), or give your grammars other
names.

## The index.languages slot

Index asks the `index.languages` [slot](/docs/hooks/#plugin-slots) which specs
can index a file. A layer is `function(prev, file)`:

| Argument | Meaning |
|----------|---------|
| `prev` | The layer below. Call `prev(file)` to get its answer. |
| `file.path` | The path index was given. |
| `file.name` | The base name, like `Main.hs` or `Makefile`. |
| `file.ext` | The text after the last dot, like `hs`. `nil` when the name has no dot. |

A layer returns a list. Each item is one of:

| Item | Meaning |
|------|---------|
| A spec table | See the fields below. |
| A factory | `function(U)` that returns a spec. Index calls each function once and freezes the spec it returns, so hand out the same function every time, like the one `require` returns. |
| A string | An error. Index shows it only when no other item works. |

`prev` builds a new list on each call, so add to it in place. It can also
return `nil` and an error, so start from `specs or { err }` as the Haskell
layer does. Never return a table you keep between calls, because the layer
above may add to it. An empty list means "unsupported file type". A layer that
never calls `prev` takes the file away from every layer below it.

### Sharing an extension

Index tries the items in list order. The first one that indexes a tree with no
syntax errors wins. If every one that worked hit a syntax error, index uses the
first of those. When all of them fail, index reports each error in list order.

A layer that appends puts its entry after those from the layers below. This is
how two languages share an extension, like C and Objective-C for `.h`, and the
grammar that parses the file cleanly wins. To go ahead of a built-in spec,
insert at position 1.

### Spec fields (version 1)

| Field | Type | Required | Meaning |
|-------|------|----------|---------|
| `version` | number | yes | `1`. |
| `parser` | string | yes | The name you passed to `add`, or a compiled-in one. |
| `query` | string | unless `extract` | A query with the capture names below. |
| `import_separator` | string | unless `extract` | Splits and joins import paths, like `"."` or `"::"`. |
| `extract` | function | no | `(source, root, parser)` returns the skeleton text, or `nil` and an error. Replaces the query. |
| `scopes` | table | no | Node kinds whose children count as top level, like `{ declarations = true }`. |
| `shown_attrs` | list | no | Substrings. An `@attribute` that contains one shows above an entry whose pattern sets `attributes`. |
| `import_paths` | function | no | `(text)` returns a list of paths, each a list of segments. Replaces the split on `import_separator`. |
| `is_test_node` | function | no | `(node, source, attrs)` gets each child of the root and the attributes in front of it. Return `true` to fold it into the `tests:` line. |
| `validate_root` | function | no | `(root)` returns an error string to reject the tree. |
| `summaries` | table | no | Maps a capture name to a `(node, source)` function that returns the text for that piece. |

Index skips a spec with the wrong `version` or a field of the wrong type, and
reports why when no other spec works.

The built-in specs in
[`plugins/index/lang/`](https://github.com/tontinton/maki/tree/main/plugins/index/lang)
and
[`plugins/languages/languages/`](https://github.com/tontinton/maki/tree/main/plugins/languages/languages)
are the best examples. They leave out `version` and `parser`, because index
and the `languages` plugin set those two outside the spec files. Yours must
set both.

### Capture names

Patterns match only at the top level of the file and of each `scopes` node.

| Capture | Marks |
|---------|-------|
| `@definition.<kind>` | A declaration. `function`, `routine`, `method`, `impl`, `type`, `trait`, `class`, `constant`, `module`, and `macro` pick its section. |
| `@definition.method`, `.field`, `.variant` | A member, shown as a line under the `type`, `trait`, `impl`, `class`, or `routine` around it. Outside one, a method gets its own entry and a field or variant is dropped. |
| `@definition.group` | A part of a container. Its text and a dot go in front of each member inside it. |
| `@name`, `@context` | Pieces of the entry's line, in source order. |
| `@context.short` | A piece cut to 60 characters. |
| `@context.trailing` | A piece that goes at the end of the line. |
| `@start` | A node whose first line starts the entry's line range. |
| `@import` | An import. `@path` marks each path in it, `@path.prefix` what every path starts with, and `@import.keyword` the kind of import. |
| `@doc`, `@doc.module` | A doc comment in front of a declaration, or the module's own. |
| `@attribute` | An attribute in front of a declaration. |

Any other capture only serves a predicate. When several patterns match one
node, the first pattern in the query wins.

A pattern can set these properties with `#set!`, like `(#set! kept "true")`:

| Property | Effect |
|----------|--------|
| `prefix`, `suffix` | Text at the start or end of the line. |
| `spaced` | A space between pieces that touch in the source. |
| `short` | The cut length for `@context.short`. |
| `kept` | Shows this field or variant even past the first 8. |
| `ranged` | Shows a member's line range. Methods always show it. |
| `attributes` | Shows the matching `shown_attrs` above the entry. |

### Helpers (U, version 1)

A factory gets `U`, the frozen helpers index's own specs use. A plugin's
`require` finds only its own modules and the shared `lib` ones, so `U` is the
way to reach index's code. Most of it serves an `extract` that builds entries
itself.

| Field | Meaning |
|-------|---------|
| `SECTION` | Section ids for `new_entry`: `Import`, `Module`, `Constant`, `Type`, `Trait`, `Impl`, `Function`, `Class`, `Macro`, and the rest index uses. |
| `FIELD_TRUNCATE_THRESHOLD` | `8`, the members shown before the rest fold. |
| `get_text(node, source)` | The node's text. |
| `line_start(node)`, `line_end(node)` | The node's first and last line, from 1. |
| `find_child(node, kind)` | The first child of that kind, or `nil`. |
| `compact_ws(s)` | `s` with each run of whitespace as one space. |
| `truncate(s, max)` | `s` cut to `max` characters, ending in `[truncated]`. |
| `new_entry(section, node, text)` | A skeleton entry. Add member lines to its `children` list. |
| `ranged(text, range)` | A member line that shows its range. |
| `format_range(s, e)` | A range like `[3-9]`. |
| `truncated_msg(total)` | The `[N more truncated]` line for a container with `total` members. |
| `new_import_entry(node, paths, keyword)` | An import entry. |
| `simple_import(node, source, prefixes, sep)` | An import entry for a plain import statement. `prefixes` are Lua patterns cut from the front of its text. |
| `expand_import(text, sep)` | Flat paths from a grouped import like `std::{fs, net::{TcpStream}}`. |
| `format_skeleton(entries, test_lines, module_doc, import_sep)` | The skeleton text. |

## Building the grammar

```sh
git clone https://github.com/tree-sitter/tree-sitter-haskell
cd tree-sitter-haskell
tree-sitter build --wasm -o haskell.wasm
zstd -19 haskell.wasm  # optional, gives a smaller haskell.wasm.zst
```

Use the tree-sitter CLI 0.26 or newer, which downloads the wasi-sdk toolchain
itself. Maki accepts grammar ABI versions 13 to 15. If your CLI generates a
newer ABI, run `tree-sitter generate --abi 15` before you build.

A Wasm scanner cannot call stdio functions or `exit`. Patch such calls out
before you build, as the
[`build.sh`](https://github.com/tontinton/maki/blob/main/plugins/languages/build.sh)
of the `languages` plugin does for Swift.

Besides the name rules in the
[`add` reference](/docs/lua-api/#maki-treesitter-language-add), `add` refuses
a grammar when:

- The file does not end in `.wasm` or `.wasm.zst`, or is not a regular file.
- The file, or the module inside a `.zst`, is larger than 128 MiB.
- The module lacks the `dylink.0` section that `tree-sitter build --wasm`
  writes, or asks there for more than 128 MiB of memory or 65536 table
  entries.
- The module imports `tree_sitter_debug_message`, because its output would
  land in the terminal. Remove debug printing from the scanner.

## Permissions and trust

A grammar is native code. tree-sitter runs the lexer and scanner inside Wasm,
so a memory bug there only fails the parse. But tree-sitter's C code trusts
the parse tables the grammar hands it, so a broken or hostile grammar can
crash maki or read its memory. That is why a grammar from a package needs
`run`. Install a language pack only from a source you would let run commands
on your machine.

| Action | Needs |
|--------|-------|
| `add` by name, for a grammar an enabled built-in plugin ships | nothing |
| `add` by name, for a grammar a package ships | `run` in that package |
| `add` with a path | `run` in the calling plugin. Without it, `add` raises. |
| Layering `index.languages` | `fs_read`. Without it, maki skips the layer. |

## When things fail

| Situation | What happens |
|-----------|--------------|
| Nothing ships the grammar | `add` returns `nil` and "language not found". |
| Only packages without `run` ship it | `add` returns `nil` and an error that names the package and the permission to grant. |
| `add` refuses the file, as listed above | `add` returns `nil` and an error. A fixed file loads on the next `add`. |
| The grammar fails to load: it does not compile, lacks its `tree_sitter_<symbol>` function, or has an unsupported ABI | `add` returns `nil` and an error. The same file and symbol fail the same way until maki restarts, `/reload` included. A rebuilt file tries again. |
| A load takes more than 60 seconds | `add` fails. The compile keeps going in the background, so a later `add` succeeds. If it never ends, every later `add` of that file fails at once. |
| The name is bound to another file | `add` fails until `/reload`. |
| The scanner traps or needs more than 128 MiB of memory | That parse fails and the entry loses its turn. The next parse tries again. |
| A parse takes more than 10 seconds | Maki cancels it and that parse fails. The grammar stays usable. |
| The scanner never returns | The parse fails after 10 seconds. Later parses with that grammar fail at once with "still busy" until the scanner returns. Maki cannot stop it, so it holds one thread until maki exits. |
| A layer throws | Maki skips that layer and runs the rest of the chain. |

## Compiled code cache

Maki keeps compiled grammars in the `wasmtime` directory under its
[cache directory](/docs/configuration/#directory-layout), like
`~/.cache/maki/wasmtime` on Linux. wasmtime trims it once it passes 512 MiB.
You can delete it at any time, and the next load compiles again.

## Beyond index

Once `add` has loaded a grammar,
[`maki.treesitter.get_parser`](/docs/lua-api/#maki-treesitter-get_parser) and
queries work with it like with a compiled-in one. Call `add("kotlin")` first
to use the Kotlin grammar of the `languages` plugin outside index. With a Wasm
grammar, [`parser:parse()`](/docs/lua-api/#LanguageTree-parse) yields, so
call it where Lua can wait.
[`maki.ui.input_rules`](/docs/lua-api/#maki-ui-input_rules) takes compiled-in
grammars only.
