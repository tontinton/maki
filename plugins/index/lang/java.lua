return function(_U)
  local MODIFIERS = [[
    (modifiers [
      (annotation) (marker_annotation) "public" "private" "protected" "static" "final" "abstract" "default"
      "synchronized" "native" "transient" "volatile" "sealed" "non-sealed" "strictfp"
    ]? @context)?
  ]]
  local METHOD = [[
    (method_declaration
      MODIFIERS type_parameters: (_)? @context type: (_) @context name: (_) @name parameters: (_) @context
    ) @definition.method
  ]]
  local FIELD = [[
    ((%s MODIFIERS type: (_) @context . declarator: (variable_declarator name: (_) @name)) @definition.field
      (#set! ranged "true"))
  ]]

  return {
    import_separator = ".",
    query = ([[
      ((block_comment) @doc (#match? @doc "^/\\*\\*"))

      (import_declaration (_) @path.prefix (asterisk) @path) @import
      (import_declaration [(identifier) (scoped_identifier)] @path) @import
      (package_declaration [(identifier) (scoped_identifier)] @name) @definition.module

      (class_declaration
        MODIFIERS "class" @context name: (_) @name type_parameters: (_)? @context
        superclass: (_)? @context interfaces: (_)? @context) @definition.class
      (class_declaration body: (class_body [
        %s
        (constructor_declaration MODIFIERS name: (_) @name parameters: (_) @context) @definition.method
        %s
      ]))
      (record_declaration
        MODIFIERS "record" @context name: (_) @name type_parameters: (_)? @context
        parameters: (_) @context interfaces: (_)? @context) @definition.class

      (interface_declaration
        MODIFIERS "interface" @context name: (_) @name type_parameters: (_)? @context
        (extends_interfaces)? @context) @definition.trait
      (interface_declaration body: (interface_body [ %s %s ]))

      (enum_declaration
        MODIFIERS "enum" @context name: (_) @name interfaces: (_)? @context) @definition.type
      (enum_declaration body: (enum_body (enum_constant name: (_) @name) @definition.variant) (#set! kept "true"))
      (annotation_type_declaration MODIFIERS "@interface" @context name: (_) @name) @definition.type
    ]]):format(METHOD, FIELD:format("field_declaration"), METHOD, FIELD:format("constant_declaration")):gsub(
      "MODIFIERS",
      MODIFIERS
    ),
  }
end
