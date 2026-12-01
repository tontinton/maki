return function(U)
  local get_text = U.get_text
  local expand_import = U.expand_import

  local SIGNATURE = [[
    (visibility_modifier)? @context name: (_) @name (type_parameters)? @context parameters: (_) @context
    "->"? @context return_type: (_)? @context
  ]]
  local METHODS = ("(declaration_list [(function_item %s) (function_signature_item %s)] @definition.method)"):format(
    SIGNATURE,
    SIGNATURE
  )
  local FIELDS = [[
    (%s body: (field_declaration_list (field_declaration
      (visibility_modifier) @context name: (_) @name ":" @context type: (_) @context) @definition.field)
      (#set! kept "true"))
    (%s body: (field_declaration_list (field_declaration
      name: (_) @name ":" @context type: (_) @context) @definition.field))
  ]]

  local function fields(parent)
    return FIELDS:format(parent, parent)
  end

  return {
    import_separator = "::",
    shown_attrs = { "derive", "cfg" },

    is_attr = function(node)
      return node:type() == "attribute_item"
    end,

    is_doc_comment = function(node, source)
      if node:type() ~= "line_comment" then
        return false
      end
      local text = get_text(node, source)
      return text:sub(1, 3) == "///" and text:sub(1, 4) ~= "////"
    end,

    module_docs = { line_comment = { "//!" } },

    is_test_node = function(node, source, attrs)
      local kind = node:type()
      if kind ~= "mod_item" and kind ~= "function_item" then
        return false
      end
      for _, a in ipairs(attrs) do
        local text = get_text(a, source)
        if text == "#[test]" or text == "#[cfg(test)]" or text:sub(-7) == "::test]" then
          return true
        end
      end
      return false
    end,

    import_paths = function(text)
      return expand_import(text:match("^use (.-)%;?$") or (text:gsub(";$", "")), "::")
    end,

    query = ([[
      (use_declaration
        [(scoped_identifier) (use_wildcard) (use_list) (scoped_use_list) (identifier)] @path) @import
      (use_declaration) @import @path

      ([
        (struct_item (visibility_modifier)? @context "struct" @context name: (_) @name (type_parameters)? @context)
        (union_item (visibility_modifier)? @context "union" @context name: (_) @name (type_parameters)? @context)
        (enum_item (visibility_modifier)? @context "enum" @context name: (_) @name (type_parameters)? @context)
      ] @definition.type (#set! attributes "true"))
      %s
      %s
      (enum_item body: (enum_variant_list (enum_variant name: (_) @name) @definition.variant))
      (type_item
        (visibility_modifier)? @context "type" @context name: (_) @name (type_parameters)? @context
        "=" @context type: (_) @context) @definition.type

      (function_item %s) @definition.function

      (trait_item (visibility_modifier)? @context name: (_) @name (type_parameters)? @context) @definition.trait
      (trait_item body: %s)
      (impl_item trait: (_)? @context "for"? @context type: (_) @name) @definition.impl
      (impl_item body: %s)

      (const_item (visibility_modifier)? @context name: (_) @name ":" @context type: (_) @context) @definition.constant
      (static_item
        (visibility_modifier)? @context "static" @context name: (_) @name ":" @context type: (_) @context
      ) @definition.constant
      (mod_item (visibility_modifier)? @context name: (_) @name) @definition.module
      (macro_definition name: (_) @name) @definition.macro
    ]]):format(fields("struct_item"), fields("union_item"), SIGNATURE, METHODS, METHODS),
  }
end
