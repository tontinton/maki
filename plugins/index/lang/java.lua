return function(_U)
  local METHODS = [[[
    (method_declaration
      (modifiers)? @context type_parameters: (_)? @context type: (_) @context
      name: (_) @name parameters: (_) @context)
    (constructor_declaration (modifiers)? @context name: (_) @name parameters: (_) @context)
  ] @definition.method]]
  local FIELD = [[(modifiers)? @context type: (_) @context declarator: (variable_declarator name: (_) @name)]]

  return {
    import_separator = ".",

    doc_comments = { block_comment = { "/**" } },

    import_prefixes = { "import%s+" },

    query = ([[
      (import_declaration) @import @path
      (package_declaration [(scoped_identifier) (identifier)] @name) @definition.module

      (class_declaration
        (modifiers)? @context "class" @context name: (_) @name type_parameters: (_)? @context
        superclass: (_)? @context interfaces: (_)? @context) @definition.class
      (class_declaration body: (class_body %s))
      (class_declaration body: (class_body (field_declaration %s) @definition.field))
      (record_declaration
        (modifiers)? @context "record" @context name: (_) @name type_parameters: (_)? @context
        parameters: (_) @context interfaces: (_)? @context) @definition.class

      (interface_declaration
        (modifiers)? @context "interface" @context name: (_) @name type_parameters: (_)? @context
        (extends_interfaces)? @context) @definition.trait
      (interface_declaration body: (interface_body %s))
      (interface_declaration body: (interface_body (constant_declaration %s) @definition.field))

      (enum_declaration
        (modifiers)? @context "enum" @context name: (_) @name interfaces: (_)? @context) @definition.type
      (enum_declaration body: (enum_body (enum_constant name: (_) @name) @definition.variant)
        (#set! unlimited "true"))
      (annotation_type_declaration
        (modifiers)? @context "@interface" @context name: (_) @name) @definition.type
    ]]):format(METHODS, FIELD, METHODS, FIELD),
  }
end
