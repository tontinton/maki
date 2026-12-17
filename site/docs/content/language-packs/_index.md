+++
title = "Language Packs"
weight = 25
[extra]
group = "Guides"
+++

# Language packs

The `index` tool reads the structure of a file with a tree-sitter grammar.
Maki has grammars for these languages:

- Compiled in: Bash, C, C#, C++, Go, Java, JavaScript, JSON, Lua, Markdown,
  PHP, Python, Rust, TOML, TypeScript, YAML.
- Wasm grammars from the built-in `languages` plugin: Bazel, Clojure,
  Containerfile, CSS, Dart, Elixir, Gleam, HCL, HTML, Kotlin, Make, Nix, Ruby,
  Scala, SQL, Swift, V, Zig.

A language pack adds another language without a new build of maki. It is a
[Lua package](/docs/packages/) that ships a Wasm grammar and an index spec,
which tells index what to show for the language.

## Write a language pack

This guide adds Haskell. Without a pack, index reports `.hs` files as an
unsupported file type.

### 1. Build the grammar

```sh
git clone https://github.com/tree-sitter/tree-sitter-haskell
cd tree-sitter-haskell
tree-sitter build --wasm -o haskell.wasm
```

Use the tree-sitter CLI 0.26 or newer, which downloads the wasi-sdk toolchain
itself. Maki accepts grammar ABI versions 13 to 15. If your CLI generates a
newer ABI, run `tree-sitter generate --abi 15` before you build. For a smaller
file, run `zstd -19 haskell.wasm` and ship `haskell.wasm.zst` instead.

### 2. Create the package

```text
maki-haskell/
├── plugin.toml
├── plugin/haskell.lua       # layers the index.languages slot
├── lua/haskell/spec.lua     # the index spec
└── parser/haskell.wasm      # the grammar from step 1
```

`maki.treesitter.language.add("<lang>")` looks for the grammar in `parser/`,
as `<lang>.wasm` or `<lang>.wasm.zst`. It searches only built-in plugins and
packages, so these files cannot live in `~/.config/maki/`.

To try the pack on your own machine, put the directory in
`~/.local/share/maki/site/pack/local/start/` (see
[Install by hand](/docs/packages/#install-by-hand)). To share it, push it to a
Git repository, and others can install it with
[`maki.pack.add`](/docs/packages/#install-from-git).

`plugin.toml` asks for two permissions:

```toml
[permissions]
run = true
fs_read = true
```

A grammar from a package needs `run`, because a grammar is native code (see
[Permissions and trust](#permissions-and-trust)). Every layer of the
`index.languages` slot needs `fs_read`.

### 3. Add the layer

`plugin/haskell.lua` keeps the entries of the layers below and adds one for
`.hs` files:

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

[`add`](/docs/lua-api/#maki-treesitter-language-add) runs inside the layer, so
the grammar loads only when index first sees a `.hs` file. The first load
compiles the grammar and can take several seconds. Maki caches the compiled
code on disk, so later sessions load it fast. If `add` fails, its error goes in
the list in place of the spec, and index shows it when nothing else can index
the file.

### 4. Write the spec

`lua/haskell/spec.lua` shows the module name, imports, type signatures, and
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

Run `tree-sitter parse` on a sample file to see the node and field names of
your grammar. The Haskell grammar puts imports and declarations under
`imports` and `declarations` nodes, and `scopes` makes their children count as
top level. The [reference](#spec-fields) lists every field.

### 5. Reload and check

Run [`/reload`](/docs/commands/), then ask maki to index a `.hs` file. The
result lists the module, imports, signatures, and types. Run `/reload` again
after each change to the grammar or the spec. If index reports an error, see
[Troubleshooting](#troubleshooting).

### Start from the languages plugin

For a pack with many languages, copy
[`plugins/languages`](https://github.com/tontinton/maki/tree/main/plugins/languages).
A built-in plugin has a different layout from a package, so move `init.lua` to
`plugin/languages.lua` and `languages/` to `lua/languages/`. Keep `parser/` as
it is. Give the package a name other than `languages`, and ask for `run` and
`fs_read`.

While the built-in `languages` plugin is enabled, `add` by name finds its
grammars before yours, and `add` with a path refuses the names it ships. Turn
it off with `plugins = { languages = { enabled = false } }` in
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
| A spec table | See [Spec fields](#spec-fields). |
| A factory | `function(U)` that returns a spec. Index calls each function once and freezes the spec it returns, so return the same function every time, like the one `require` returns. |
| A string | An error. Index shows it only when no other item works. |

`prev` builds a new list on each call, so add to that list and return it.
Never return a table you keep between calls, because the layer above may add
to it. `prev` can also return `nil` and an error, which is why the Haskell
layer starts from `specs or { err }`. An empty list means the file type is
unsupported. A layer that does not call `prev` hides the entries of every
layer below it.

### Which spec wins

Index tries the items in list order. The first one that indexes the file
without syntax errors wins. If every one that worked hit syntax errors, index
uses the first of those. If none works, index reports each error in list
order. A spec with the wrong `version` or a field of the wrong type counts as
an error.

This lets two languages share an extension, like C and Objective-C for `.h`.
The grammar that parses the file cleanly wins. A layer that appends puts its
entry after those of the layers below. To go before a built-in spec, insert at
position 1.

### Spec fields

Spec version 1:

| Field | Type | Required | Meaning |
|-------|------|----------|---------|
| `version` | number | yes | `1`. |
| `parser` | string | yes | The name you passed to `add`, or a compiled-in one. |
| `query` | string | unless `extract` | A query with the [capture names](#capture-names) below. |
| `import_separator` | string | unless `extract` | Splits and joins import paths, like `"."` or `"::"`. |
| `extract` | function | no | `(source, root, parser)` returns the skeleton text, or `nil` and an error. Replaces the query. |
| `scopes` | table | no | Node kinds whose children count as top level, like `{ declarations = true }`. |
| `shown_attrs` | list | no | Substrings. An `@attribute` that contains one shows above an entry whose pattern sets `attributes`. |
| `import_paths` | function | no | `(text)` returns a list of paths, each a list of segments. Replaces the split on `import_separator`. |
| `is_test_node` | function | no | `(node, source, attrs)` gets each child of the root and the attributes in front of it. Return `true` to fold it into the `tests:` line. |
| `validate_root` | function | no | `(root)` returns an error string to reject the tree. |
| `summaries` | table | no | Maps a capture name to a `(node, source)` function that returns the text for that piece. |

The built-in specs in
[`plugins/index/lang/`](https://github.com/tontinton/maki/tree/main/plugins/index/lang)
and
[`plugins/languages/languages/`](https://github.com/tontinton/maki/tree/main/plugins/languages/languages)
are good examples. They leave out `version` and `parser`, because their
plugins set those two fields. Your spec must set both.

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

### Helpers (U)

A factory gets `U`, a frozen table of the helpers that index's own specs use.
Most of them are for an `extract` function that builds entries itself.

| Field | Meaning |
|-------|---------|
| `SECTION` | Section ids for `new_entry`: `Import`, `Module`, `Constant`, `Rule`, `Instruction`, `Target`, `Block`, `Type`, `Trait`, `Impl`, `Function`, `Class`, `Macro`, `Form`, `Heading`. |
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

### Grammar requirements

Besides the name rules in the
[`add` reference](/docs/lua-api/#maki-treesitter-language-add), `add` refuses
a grammar when:

- The file does not end in `.wasm` or `.wasm.zst`, or is not a regular file.
- The file, or the module inside a `.zst`, is larger than 128 MiB.
- The module lacks the `dylink.0` section that `tree-sitter build --wasm`
  writes, or asks there for more than 128 MiB of memory or 65536 table
  entries.
- The module imports `tree_sitter_debug_message`. Remove debug printing from
  the scanner.

A Wasm scanner cannot call stdio functions or `exit`. Patch such calls out
before you build, as the
[`build.sh`](https://github.com/tontinton/maki/blob/main/plugins/languages/build.sh)
of the `languages` plugin does for Swift.

## Permissions and trust

A grammar is native code. tree-sitter runs the lexer and scanner inside Wasm,
so a memory bug there only fails the parse. However, tree-sitter's C code
trusts the parse tables the grammar hands it, so a broken or hostile grammar
can crash maki or read its memory. That is why a grammar from a package needs
`run`. Install a language pack only from a source you would let run commands
on your machine.

| Action | Needs |
|--------|-------|
| `add` by name, for a grammar an enabled built-in plugin ships | nothing |
| `add` by name, for a grammar a package ships | `run` in that package |
| `add` with a path | `run` in the calling plugin. Without it, `add` raises. |
| Layering `index.languages` | `fs_read`. Without it, maki skips the layer. |

## Troubleshooting

| Situation | What happens |
|-----------|--------------|
| Nothing ships the grammar | `add` returns `nil` and "language not found". Check the file name in `parser/`. |
| Only packages without `run` ship it | `add` returns `nil` and an error that names the package and the permission to grant. |
| `add` refuses the file (see [Grammar requirements](#grammar-requirements)) | `add` returns `nil` and an error. A fixed file loads on the next `add`. |
| The grammar fails to load: it does not compile, lacks its `tree_sitter_<symbol>` function, or has an unsupported ABI | `add` returns `nil` and an error. The same file fails the same way until maki restarts, even after `/reload`. A rebuilt file is tried again. |
| A load takes more than 60 seconds | `add` fails. The compile continues in the background, so a later `add` succeeds. |
| The name is bound to another file | `add` fails until `/reload`. |
| A parse traps, needs more than 128 MiB of memory, or takes more than 10 seconds | That parse fails and index tries the next entry. The next parse tries again. |
| The scanner never returns | After 10 seconds, later parses with that grammar fail with "still busy" until the scanner returns. It holds one thread until maki exits. |
| A layer throws | Maki skips that layer and runs the rest of the chain. |

Maki keeps compiled grammars in the `wasmtime` directory under its
[cache directory](/docs/configuration/#directory-layout), like
`~/.cache/maki/wasmtime` on Linux. You can delete it at any time, and the next
load compiles again.

## Use a grammar outside index

Once `add` has loaded a grammar,
[`maki.treesitter.get_parser`](/docs/lua-api/#maki-treesitter-get_parser) and
queries work with it like with a compiled-in one. For example, call
`add("kotlin")` first to parse Kotlin with the grammar of the `languages`
plugin.
