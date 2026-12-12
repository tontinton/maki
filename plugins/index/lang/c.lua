return function(_U)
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
  local TYPEDEF_BODIES = {}
  for i, body in ipairs(BODIES) do
    TYPEDEF_BODIES[i] = ("(type_definition type: %s)"):format(body)
  end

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

    query = ([[
      ((comment) @doc (#match? @doc "^(/\\*\\*|///)"))

      (preproc_include path: (_) @path) @import

      (preproc_def name: (_) @name value: (_)? @context.short (#set! short "40")) @definition.constant
      (preproc_function_def name: (_) @name parameters: (_) @context) @definition.macro

      (function_definition %s) @definition.function
      (declaration %s) @definition.function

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
    ]]):format(SIGNATURE, SIGNATURE, table.concat(BODIES, "\n"), table.concat(TYPEDEF_BODIES, "\n")),
  }
end
