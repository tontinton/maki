return function(_U)
  local MODIFIERS = "(attribute_list)* @context (modifier)* @context"
  local METHODS = [[
    body: (declaration_list [
      (method_declaration
        MODIFIERS returns: (_) @context name: (_) @name type_parameters: (_)? @context parameters: (_) @context)
      (constructor_declaration MODIFIERS name: (_) @name parameters: (_) @context)
    ] @definition.method)
  ]]
  local FIELDS = [[
    body: (declaration_list [
      (field_declaration MODIFIERS
        (variable_declaration type: (_) @context [(variable_declarator name: (_) @name) "," @context]))
      (property_declaration MODIFIERS type: (_) @context name: (_) @name)
    ] @definition.field (#set! ranged "true"))
  ]]

  return {
    import_separator = ".",
    query = ([[
      ((comment) @doc (#match? @doc "^///"))

      (using_directive (_) @path .) @import
      (namespace_declaration name: (_) @name) @definition.module
      (file_scoped_namespace_declaration name: (_) @name) @definition.module

      (class_declaration
        MODIFIERS "class" @context name: (_) @name (type_parameter_list)? @context (base_list)? @context
      ) @definition.class
      (class_declaration %s)
      (class_declaration %s)

      (struct_declaration
        MODIFIERS "struct" @context name: (_) @name (type_parameter_list)? @context (base_list)? @context
      ) @definition.type
      (struct_declaration %s)
      (struct_declaration %s)

      (interface_declaration
        MODIFIERS "interface" @context name: (_) @name type_parameters: (_)? @context (base_list)? @context
      ) @definition.trait
      (interface_declaration %s)
      (interface_declaration %s)

      (enum_declaration MODIFIERS "enum" @context name: (_) @name) @definition.type
      (enum_declaration
        body: (enum_member_declaration_list (enum_member_declaration name: (_) @name) @definition.variant)
        (#set! kept "true"))

      (record_declaration
        MODIFIERS "record" @context name: (_) @name (type_parameter_list)? @context (parameter_list)? @context
        (base_list)? @context) @definition.type
    ]]):format(METHODS, FIELDS, METHODS, FIELDS, METHODS, FIELDS):gsub("MODIFIERS", MODIFIERS),
  }
end
