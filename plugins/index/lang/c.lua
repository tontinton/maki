return function(U)
  local FUNCTION = "(function_declarator declarator: (_) @name parameters: (_) @context)"
  local POINTER = '(pointer_declarator "*" @context declarator: %s)'
  local SIGNATURE = ("type: (_)? @context declarator: [ %s %s %s %s ]"):format(
    FUNCTION,
    POINTER:format(FUNCTION),
    POINTER:format(POINTER:format(FUNCTION)),
    POINTER:format(POINTER:format(POINTER:format(FUNCTION)))
  )
  local FIELD = '(field_declaration [_ (ERROR)] @context (#not-eq? @context ";")) @definition.field'
  local BODIES = {
    ("(struct_specifier body: (field_declaration_list %s))"):format(FIELD),
    ("(union_specifier body: (field_declaration_list %s))"):format(FIELD),
    '(enum_specifier body: (enumerator_list (enumerator name: (_) @name) @definition.variant) (#set! kept "true"))',
  }
  local TYPEDEF_BODIES, VARIABLE_BODIES = {}, {}
  for i, body in ipairs(BODIES) do
    TYPEDEF_BODIES[i] = ("(type_definition type: %s)"):format(body)
    VARIABLE_BODIES[i] = ("(declaration type: %s)"):format(body)
  end

  -- What the line of a file-scope variable starts with. A type with a body
  -- shows only its keyword and tag: its fields are members.
  local VARIABLE_START = "(declaration [(storage_class_specifier) (type_qualifier)] @context type: (_) %s)"
    .. ' (declaration type: [(_ !body) @context (_ ["struct" "union" "enum" name: (_)] @context body: (_))] %s)'
  local TABLE = "declarator: (init_declarator declarator: (_) @name value: (initializer_list (initializer_pair)))"

  -- A function-like macro often holds the bit layout or the formula that the
  -- model needs, so its body shows, up to this many bytes.
  local MACRO_BODY_LENGTH = 80

  return {
    import_separator = "/",
    scopes = { preproc_ifdef = true, preproc_if = true, linkage_specification = true, declaration_list = true },

    import_paths = function(text)
      local path = {}
      for part in text:gsub("[<>\"']", ""):gmatch("[^/]+") do
        path[#path + 1] = part
      end
      return { path }
    end,

    summaries = {
      ["context.body"] = function(node, source)
        local text = U.get_text(node, source):gsub("\\\n", " ")
        return U.truncate(U.compact_ws(text), MACRO_BODY_LENGTH)
      end,
    },

    query = ([[
      ((comment) @doc (#match? @doc "^(/\\*\\*|///)"))

      (preproc_include path: (_) @path) @import

      ; The #define of an include guard tells the model nothing. Its kind has
      ; no section, so it shows nowhere.
      (preproc_ifdef "#ifndef" name: (identifier) @guard
        (preproc_def name: (identifier) @guarded !value) @definition.guard
        (#eq? @guard @guarded))
      (preproc_def name: (_) @name value: (_)? @context.short (#set! short "40")) @definition.constant
      (preproc_function_def name: (_) @name parameters: (_) @context value: (_)? @context.body) @definition.macro

      (function_definition %s) @definition.function
      (declaration %s) @definition.function

      ; A file-scope variable, such as `static ops_t ops = { .read = read_v2 }`.
      ; Each branch captures one part of the line, and the index puts them
      ; together. A single branch for the whole line makes tree-sitter check
      ; every mix of the parts, and the query then compiles much slower.

      ; A table of designated members lists them, so the model sees which
      ; function does which job. Its own line leaves the value out.
      [%s] @definition.variable
      (declaration declarator: (init_declarator value: (initializer_list
        (initializer_pair) @context.short @definition.field)))

      ; Every declarator and the commas between them, so a declaration that
      ; initializes only some of its variables keeps the rest. A function
      ; prototype matches the first branches too, but the function pattern above
      ; wins.
      ([
        %s
        (declaration declarator: (init_declarator declarator: (_) @name "=" @context value: (_) @context.short))
        (declaration declarator: [
          (attributed_declarator)
          (pointer_declarator)
          (array_declarator)
          (parenthesized_declarator)
          (identifier)
        ] @name)
        (declaration "," @context)
      ] @definition.variable (#set! short "40"))

      (struct_specifier "struct" @context name: (_)? @name) @definition.type
      (union_specifier "union" @context name: (_)? @name) @definition.type
      (enum_specifier "enum" @context name: (_)? @name) @definition.type
      %s

      (type_definition "typedef" @context
        type: [
          (struct_specifier "struct" @context name: (_)? @context body: (_))
          (union_specifier "union" @context name: (_)? @context body: (_))
          (enum_specifier "enum" @context name: (_)? @context body: (_))
        ]
        [declarator: (_) ","] @name) @definition.type
      (type_definition type: [
        (struct_specifier "struct" @context name: (_) @name !body)
        (union_specifier "union" @context name: (_) @name !body)
        (enum_specifier "enum" @context name: (_) @name !body)
      ] @definition.type)
      (type_definition "typedef" @context
        type: [(primitive_type) (sized_type_specifier) (type_identifier) (macro_type_specifier)] @context
        [declarator: (_) ","] @name) @definition.type
      %s
    ]]):format(
      SIGNATURE,
      SIGNATURE,
      VARIABLE_START:format(TABLE, TABLE),
      VARIABLE_START:format("", ""),
      table.concat(BODIES, "\n"),
      table.concat(TYPEDEF_BODIES, "\n") .. "\n" .. table.concat(VARIABLE_BODIES, "\n")
    ),
  }
end
