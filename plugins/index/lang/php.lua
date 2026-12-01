return function(U)
  local SEPARATOR = "\\"
  local USE_NOISE = { "^use%s+", "^function%s+", "^const%s+", "^\\", "%s+as%s+[%w_]+", ";%s*$" }

  local MODIFIERS = [[[
    (visibility_modifier) (static_modifier) (abstract_modifier) (final_modifier) (readonly_modifier)
  ]* @context]]
  local SIGNATURE =
    '"function" @context name: (_) @name parameters: (_) @context ":"? @context return_type: (_)? @context'
  local INTERFACES = "(class_interface_clause)? @context"

  local MEMBERS = ([[
    (%%s_declaration body: (declaration_list (method_declaration %s %s) @definition.method))
    (%%s_declaration body: (declaration_list (property_declaration
      %s type: (_)? @context (property_element name: (_) @name)) @definition.field))
  ]]):format(MODIFIERS, SIGNATURE, MODIFIERS)

  local function members(keyword)
    return MEMBERS:format(keyword, keyword)
  end

  return {
    import_separator = SEPARATOR,

    doc_comments = { comment = { "/**" } },

    import_paths = function(text)
      for _, noise in ipairs(USE_NOISE) do
        text = text:gsub(noise, "")
      end
      return U.expand_import(text, SEPARATOR)
    end,

    query = table.concat({
      "(namespace_use_declaration (namespace_use_clause . [(qualified_name) (name)] @path)) @import",
      "(namespace_use_declaration body: (_)) @import @path",
      "(namespace_definition name: (_) @name) @definition.module",
      ('(class_declaration %s "class" @context name: (_) @name (base_clause)? @context %s) @definition.class'):format(
        MODIFIERS,
        INTERFACES
      ),
      '(interface_declaration "interface" @context name: (_) @name (base_clause)? @context) @definition.trait',
      '(trait_declaration "trait" @context name: (_) @name) @definition.trait',
      members("class"),
      members("interface"),
      members("trait"),
      ("(function_definition %s) @definition.function"):format(SIGNATURE),
      "(const_declaration (const_element . (name) @name) @definition.constant)",
      ([[(enum_declaration
        "enum" @context name: (_) @name ":"? @context (primitive_type)? @context %s) @definition.type]]):format(
        INTERFACES
      ),
      [[(enum_declaration body: (enum_declaration_list (enum_case name: (_) @name) @definition.variant)
        (#set! unlimited "true"))]],
    }, "\n"),
  }
end
