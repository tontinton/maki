+++
title = "Language Packs"
weight = 25
[extra]
group = "Guides"
+++

# Language packs

The `index` tool reads a file's structure with a tree-sitter grammar. Maki
compiles in grammars for over 30 languages. A language pack adds one more
without a rebuild: a grammar compiled to Wasm, an index spec that says what to
show, and a few lines of Lua that connect them.

A pack is an ordinary [Lua package](/docs/packages/), so you install, pin, and
update it the same way.

## Layout

```text
maki-haskell/
├── plugin.toml              # asks for fs_read
├── plugin/haskell.lua       # the index.languages layer
├── lua/haskell/spec.lua     # the index spec
└── grammars/haskell.wasm    # built with tree-sitter build --wasm
```

## Example: Haskell

Haskell is not compiled in, so without a pack `index` reports `.hs` files as an
unsupported file type.

`plugin.toml` asks for `fs_read`, which the `index.languages` slot requires of
every layer:

```toml
[permissions]
fs_read = true
```

`plugin/haskell.lua` answers for `.hs` files and hands every other file to the
layer below:

```lua
local spec

maki.api.set_slot("index.languages", function(prev, file, U)
  if file.ext ~= "hs" then
    return prev(file, U)
  end
  if not spec then
    local ok, err = maki.treesitter.language.add("haskell", {
      path = assert(maki.pack.path("grammars/haskell.wasm")),
    })
    if not ok then
      return nil, err
    end
    spec = require("haskell.spec")(U)
  end
  return { spec }
end)
```

[`add`](/docs/lua-api/#maki-treesitter-language-add) runs on the first `.hs`
file, so a session that never indexes one pays nothing. That first load
compiles the grammar to machine code, which can take several seconds for a
large grammar. Maki caches the compiled code on disk, so later sessions load it
fast. Keep the spec in a variable, because index compiles the query once per
spec table.

[`maki.pack.path`](/docs/lua-api/#maki-pack-path) resolves a path inside the
pack directory. It returns `nil` and an error for an absolute path or a path
that contains `..`. A failed `assert` in a layer only skips that layer.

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

## The index.languages slot

Index asks the `index.languages` [slot](/docs/hooks/#plugin-slots) which specs
can index a file. A layer is `function(prev, file, U)`:

| Argument | Meaning |
|----------|---------|
| `prev` | The layer below. Call it with `(file, U)` to get its answer. |
| `file.path` | The path index was given. |
| `file.name` | The file name, like `Main.hs` or `Makefile`. |
| `file.ext` | The text after the last dot, without the dot. `nil` when there is none. |
| `U` | Helpers index's own specs use, like `get_text` and `new_entry`. Read only. |

A layer answers with a list of specs, or `nil` and an error. An empty list, or
`nil` with no error, means "unsupported file type". A single spec outside a
list is an error.

### Spec fields (version 1)

| Field | Type | Required | Meaning |
|-------|------|----------|---------|
| `version` | number | yes | Always `1`. |
| `parser` | string | yes | Language name, compiled in or passed to `add`. |
| `query` | string | unless `extract` | A tree-sitter query using the capture names below. |
| `import_separator` | string | unless `extract` | Splits and joins import paths, like `"."` or `"::"`. |
| `extract` | function | no | `(source, root, parser)` returns the skeleton text. Replaces the query. |
| `scopes` | table | no | Node kinds whose children count as top level, like `{ declarations = true }`. |
| `shown_attrs` | list | no | Words. An attribute containing one shows above an entry whose pattern sets `attributes`. |
| `import_paths` | function | no | `(text)` returns a list of paths, each a list of segments. |
| `is_test_node` | function | no | `(node, source, attrs)` returns true for a test, which folds into the `tests:` line. |
| `validate_root` | function | no | `(root)` returns an error string to reject the tree. |
| `summaries` | table | no | Capture name to `(node, source)` function that words that piece of a line. |

Index skips a spec with the wrong `version` or a field of the wrong type, and
reports why when no other spec works.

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
are the best reference. Each one is a function of `U` that returns a spec.
Index sets `version` and `parser` on its own specs, so yours must set both.

### Sharing an extension

Two languages can claim one extension, like C and Objective-C for `.h`. Each
layer adds its spec to the list from `prev` instead of replacing it:

```lua
maki.api.set_slot("index.languages", function(prev, file, U)
  local specs, err = prev(file, U)
  if file.ext ~= "h" or not specs then
    return specs, err
  end
  -- objc_spec adds the grammar and builds the spec, like the Haskell layer
  table.insert(specs, objc_spec(U))
  return specs
end)
```

Index parses the file with each spec in order and uses the first that parses
with no errors. If none does, it uses the first that parsed at all. Append your
spec to act as a fallback, or insert it at position 1 to take over. A spec that is malformed
or whose grammar fails only loses its turn, so a spec whose `add` failed can
stay in the list. When every spec fails, index reports the first error.

## Building the grammar

```sh
git clone https://github.com/tree-sitter/tree-sitter-haskell
cd tree-sitter-haskell
tree-sitter build --wasm -o haskell.wasm
```

The tree-sitter CLI 0.26 or newer downloads the wasi-sdk toolchain itself.
Maki accepts grammar ABI versions 13 to 15. If your CLI generates a newer ABI,
run `tree-sitter generate --abi 15` before you build.

`add` refuses a grammar when:

- The path does not end in `.wasm`.
- The module does not export `tree_sitter_<symbol>`. `symbol` is the language
  name unless you pass `symbol_name`. Pass it when you add a grammar under a
  name other than the `name` in its `grammar.js`.
- The module imports `tree_sitter_debug_message`, because its output would
  land in the terminal. Remove debug printing from the scanner before you
  build.
- The language name or symbol uses anything other than ASCII letters, digits,
  and `_`.

## Permissions

| Action | Needs |
|--------|-------|
| `add` with a `.wasm` inside the pack directory | nothing |
| `add` with any other path, including a symlink that leads out of the pack | `fs_read` |
| Layering `index.languages` | `fs_read`. Without it, maki skips the layer. |

A denied `add` raises a permission error. Without `fs_read`, a missing grammar
raises the same error, even inside the pack, so a pack cannot probe what exists
beyond its directory.

## When things fail

| Situation | What happens |
|-----------|--------------|
| `add` fails: bad module, missing export, debug hook, unsupported ABI | `add` returns `nil` and an error. Later calls return the same error until restart. |
| The name belongs to a compiled-in language | `add` fails. Compiled-in grammars cannot be replaced. |
| The name is already loaded from another file | `add` fails. A name stays bound to its first file. |
| The host has no Wasm engine | `add` fails with "Wasm grammars are unavailable on this host". |
| The scanner traps or needs more than 128 MiB of memory | That parse fails and the spec loses its turn. The next parse tries again. |
| A load runs past 60 seconds, or a parse past 10 seconds | The language is disabled until maki restarts. |
| The `.wasm` changes on disk | Maki keeps the first load until restart. |
| The grammar is corrupt or hand-crafted | It can crash maki when you add it, because maki cannot check the scanner's function table before the grammar's startup code runs. Only install packs you trust. |
| A layer throws | The layer is skipped, and the chain carries on. |
| A layer returns `nil` and an error | `index` reports the error. |

## Beyond index

After `add`, a pack grammar works with
[`maki.treesitter.get_parser`](/docs/lua-api/#maki-treesitter-get_parser) and
queries like a compiled-in one. `add` with a path and a Wasm
[`parser:parse()`](/docs/lua-api/#LanguageTree-parse) both yield, so call them
where Lua can wait, like a tool handler or a slot layer. Compiled-in grammars
parse anywhere.
[`maki.ui.input_rules`](/docs/lua-api/#maki-ui-input_rules) takes compiled-in
grammars only.
