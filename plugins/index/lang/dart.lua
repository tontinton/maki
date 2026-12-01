return function(_U)
  local SIGNATURE = [==[[
    (function_signature) (getter_signature) (setter_signature) (operator_signature) (constructor_signature)
    (constant_constructor_signature) (factory_constructor_signature) (redirecting_factory_constructor_signature)
  ] @context]==]
  local MEMBERS = {
    ("(method_declaration signature: (method_signature %s)) @definition.method"):format(SIGNATURE),
    ("(declaration %s) @definition.method"):format(SIGNATURE),
    [[(declaration (type)? @context [
      (initialized_identifier_list (initialized_identifier name: (_) @name) @definition.field)
      (static_final_declaration_list (static_final_declaration name: (_) @name) @definition.field)
      (identifier_list (identifier) @name @definition.field)
    ]) (#set! unlimited "true")]],
  }
  local FUNCTIONS = {
    "function_declaration",
    "getter_declaration",
    "setter_declaration",
    "external_function_declaration",
    "external_getter_declaration",
    "external_setter_declaration",
  }
  local HEAD = "name: (_) @name type_parameters: (_)? @context"

  local function members(parent, body)
    local out = {}
    for _, pattern in ipairs(MEMBERS) do
      out[#out + 1] = ("(%s body: (%s (member_declaration %s)))"):format(parent, body, pattern)
    end
    return table.concat(out, "\n")
  end

  local function functions()
    local out = {}
    for _, node in ipairs(FUNCTIONS) do
      out[#out + 1] = ("(%s signature: (_) @context) @definition.function"):format(node)
    end
    return table.concat(out, "\n")
  end

  return {
    import_separator = ".",

    doc_comments = { documentation_comment = {} },

    query = table.concat({
      ('(class_declaration "class" @context %s superclass: (_)? @context interfaces: (_)? @context) @definition.class'):format(
        HEAD
      ),
      ('(mixin_declaration "mixin" @context %s interfaces: (_)? @context) @definition.class'):format(HEAD),
      ('(extension_type_declaration "extension" @context "type" @context %s representation: (_)? @context interfaces: (_)? @context) @definition.class'):format(
        HEAD
      ),
      members("class_declaration", "class_body"),
      members("mixin_declaration", "class_body"),
      members("extension_type_declaration", "class_body"),
      [[(extension_declaration
        "extension" @context name: (_)? @name type_parameters: (_)? @context "on" @context class: (_) @context
        body: (_)) @definition.type]],
      members("extension_declaration", "extension_body"),
      '(enum_declaration "enum" @context name: (_) @name (type_parameters)? @context) @definition.type',
      [[(enum_declaration body: (enum_body (enum_entry name: (_) @name) @definition.variant)
        (#set! unlimited "true"))]],
      functions(),
    }, "\n"),
  }
end
