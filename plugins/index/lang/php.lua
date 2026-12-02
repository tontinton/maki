return function(_U)
  local BASES = '(%s ["%s" "," (name) (qualified_name) (relative_name)] @context)?'
  local MEMBERS = [[
    (%s body: (declaration_list (method_declaration MODIFIERS SIGNATURE) @definition.method))
    ((%s body: (declaration_list (property_declaration
      MODIFIERS type: (_)? @context (property_element name: (_) @name)) @definition.field))
      (#set! ranged "true"))
  ]]
  local FRAGMENTS = {
    MODIFIERS = [[
      [(visibility_modifier) (static_modifier) (abstract_modifier) (final_modifier) (readonly_modifier)]* @context
    ]],
    SIGNATURE = [[
      "function" @context name: (_) @name parameters: (_) @context ":"? @context return_type: (_)? @context
    ]],
    IMPORTED = [[
      [
        (namespace_use_clause !alias [(qualified_name) (name)] @path)
        (namespace_use_clause [(qualified_name) (name)] @path alias: (_))
      ]
    ]],
    EXTENDS = BASES:format("base_clause", "extends"),
    IMPLEMENTS = BASES:format("class_interface_clause", "implements"),
    CLASS = MEMBERS:format("class_declaration", "class_declaration"),
    INTERFACE = MEMBERS:format("interface_declaration", "interface_declaration"),
    TRAIT = MEMBERS:format("trait_declaration", "trait_declaration"),
  }
  local QUERY = [[
    ((comment) @doc (#match? @doc "^/\\*\\*"))

    (namespace_use_declaration IMPORTED) @import
    (namespace_use_declaration (namespace_name) @path.prefix (namespace_use_group IMPORTED)) @import
    (namespace_definition name: (_) @name) @definition.module

    (class_declaration MODIFIERS name: (_) @name EXTENDS IMPLEMENTS) @definition.class
    CLASS
    (interface_declaration name: (_) @name EXTENDS) @definition.trait
    INTERFACE
    (trait_declaration name: (_) @name) @definition.trait
    TRAIT

    (enum_declaration
      "enum" @context name: (_) @name ":"? @context (primitive_type)? @context IMPLEMENTS) @definition.type
    ((enum_declaration body: (enum_declaration_list (enum_case name: (_) @name) @definition.variant))
      (#set! kept "true"))

    (function_definition SIGNATURE) @definition.function
    (const_declaration (const_element . (name) @name) @definition.constant)
  ]]

  return {
    import_separator = "\\",
    query = QUERY:gsub("%u+", FRAGMENTS):gsub("%u+", FRAGMENTS),
  }
end
