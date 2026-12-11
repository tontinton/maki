return function(_U)
  local FUNCTION = [[(function_signature
    return_type: (_)? @context.trailing name: (_) @name
    (type_parameters)? @context (formal_parameter_list) @context)]]
  local GETTER = '(getter_signature return_type: (_)? @context.trailing "get" @context name: (_) @name)'
  local SETTER = '(setter_signature "set" @context name: (_) @name (formal_parameter_list) @context)'
  local CONSTRUCTOR = "(%s name: _ @name (formal_parameter_list) @context)"
  local SIGNATURE = table.concat({
    FUNCTION,
    GETTER,
    SETTER,
    "(operator_signature) @context",
    CONSTRUCTOR:format("constructor_signature"),
    CONSTRUCTOR:format("constant_constructor_signature"),
    CONSTRUCTOR:format("factory_constructor_signature"),
    CONSTRUCTOR:format("redirecting_factory_constructor_signature"),
  }, " ")
  local METHODS = ([[
    (member_declaration [
      (method_declaration signature: (method_signature [%s]))
      (declaration [%s])
    ] @definition.method)
  ]]):format(SIGNATURE, SIGNATURE)
  local FIELDS = [[
    (member_declaration (declaration (type)? @context.trailing [
      (initialized_identifier_list (initialized_identifier name: (_) @name) @definition.field)
      (static_final_declaration_list (static_final_declaration name: (_) @name) @definition.field)
      (identifier_list (identifier) @name @definition.field)
    ]))
  ]]
  local MEMBERS = "(_ body: [(class_body %s) (extension_body %s)])"

  return {
    import_separator = ".",
    query = ([[
      (documentation_comment) @doc

      (class_declaration "class" @context name: (_) @name type_parameters: (_)? @context) @definition.class
      (mixin_declaration "mixin" @context name: (_) @name type_parameters: (_)? @context) @definition.class
      (extension_type_declaration
        "extension" @context "type" @context name: (_) @name type_parameters: (_)? @context) @definition.class
      (extension_declaration "extension" @context name: (_) @name body: (_)) @definition.type
      ((extension_declaration "extension" @context !name body: (_)) @definition.type (#set! suffix " _"))
      (enum_declaration "enum" @context name: (_) @name (type_parameters)? @context) @definition.type
      %s
      (%s (#set! ranged "true") (#set! kept "true"))

      [
        (function_declaration signature: FUNCTION)
        (external_function_declaration signature: FUNCTION)
        (getter_declaration signature: GETTER)
        (external_getter_declaration signature: GETTER)
        (setter_declaration signature: SETTER)
        (external_setter_declaration signature: SETTER)
      ] @definition.function
    ]]):format(MEMBERS:format(METHODS, METHODS), MEMBERS:format(FIELDS, FIELDS)):gsub(
      "%u+",
      { FUNCTION = FUNCTION, GETTER = GETTER, SETTER = SETTER }
    ),
  }
end
