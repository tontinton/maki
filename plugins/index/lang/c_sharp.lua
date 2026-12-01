return function(_U)
  local MODIFIERS = "(attribute_list)* @context (modifier)* @context"
  local METHOD = ("(method_declaration %s returns: (_) @context name: (_) @name type_parameters: (_)? @context parameters: (_) @context)"):format(
    MODIFIERS
  )
  local PROPERTY = ("(property_declaration %s type: (_) @context name: (_) @name) @definition.field"):format(MODIFIERS)
  local CLASS_MEMBERS = ([[
    (declaration_list [
      %s
      (constructor_declaration %s name: (_) @name parameters: (_) @context)
    ] @definition.method)
    (declaration_list (field_declaration %s
      (variable_declaration type: (_) @context [(variable_declarator name: (_) @name) "," @context]+)
    ) @definition.field)
    (declaration_list %s)
  ]]):format(METHOD, MODIFIERS, MODIFIERS, PROPERTY)

  -- One pattern per member kind, each inside {container}.
  local function members(container, patterns)
    local out = {}
    for pattern in patterns:gmatch("%b()") do
      out[#out + 1] = ("(%s body: %s)"):format(container, pattern)
    end
    return table.concat(out, "\n")
  end

  local function declaration(keyword, kind)
    return ([[(%s_declaration
      %s "%s" @context name: (_) @name (type_parameter_list)? @context (base_list)? @context) @definition.%s]]):format(
      keyword,
      MODIFIERS,
      keyword,
      kind
    )
  end

  return {
    import_separator = ".",

    doc_comments = { single_line_doc_comment = {}, comment = { "///" } },

    import_prefixes = { "using%s+" },

    query = table.concat({
      "(using_directive) @import @path",
      [[[
        (namespace_declaration name: (_) @name)
        (file_scoped_namespace_declaration name: (_) @name)
      ] @definition.module]],
      declaration("class", "class"),
      members("class_declaration", CLASS_MEMBERS),
      declaration("struct", "type"),
      members("struct_declaration", CLASS_MEMBERS),
      declaration("interface", "trait"),
      members(
        "interface_declaration",
        ("(declaration_list %s @definition.method)\n(declaration_list %s)"):format(METHOD, PROPERTY)
      ),
      ([[(enum_declaration %s "enum" @context name: (_) @name (base_list)? @context) @definition.type]]):format(
        MODIFIERS
      ),
      [[(enum_declaration body: (enum_member_declaration_list
        (enum_member_declaration name: (_) @name) @definition.variant) (#set! unlimited "true"))]],
      ([[(record_declaration
        %s "record" @context name: (_) @name (type_parameter_list)? @context
        (parameter_list)? @context (base_list)? @context) @definition.type]]):format(MODIFIERS),
    }, "\n"),
  }
end
