return function(_U)
  return {
    import_separator = "/",
    query = [[
      (comment) @doc

      (import_declaration (import_spec path: (_) @path)) @import
      (import_declaration (import_spec_list (import_spec path: (_) @path))) @import

      (function_declaration
        name: (_) @name type_parameters: (_)? @context parameters: (_) @context result: (_)? @context
      ) @definition.function
      (method_declaration
        receiver: (_) @context name: (_) @name parameters: (_) @context result: (_)? @context) @definition.method

      (type_declaration (type_spec
        name: (_) @name type: [(struct_type "struct" @context) (interface_type "interface" @context)]
      ) @definition.type)
      (type_declaration (type_spec name: (_) @name type: (_) @context.short) @definition.type)
      (type_declaration (type_alias name: (_) @name "=" @context type: (_) @context) @definition.type)

      (type_declaration (type_spec type: (struct_type (field_declaration_list
        (field_declaration [name: (_) ","]? @name type: (_) @context) @definition.field))))
      (type_declaration (type_spec type: (interface_type
        (method_elem name: (_) @name parameters: (_) @context result: (_)? @context) @definition.method)))
      (type_declaration (type_spec type: (interface_type (type_elem) @context.short @definition.method)))

      (const_declaration (const_spec [(identifier) ","] @name type: (_)? @context) @definition.constant)
      (var_declaration "var" @context [
        (var_spec [name: (_) ","] @name type: (_)? @context) @definition.constant
        (var_spec_list (var_spec [name: (_) ","] @name type: (_)? @context) @definition.constant)
      ])
    ]],
  }
end
