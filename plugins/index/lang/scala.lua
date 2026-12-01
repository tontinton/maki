return function(U)
  local MODIFIERS = "(modifiers)? @context"
  local SIGNATURE = MODIFIERS
    .. ' "def" @context name: (_) @name parameters: (_)* @context ":"? @context return_type: (_)? @context'
  local FUNCTION = ("[(function_definition %s) (function_declaration %s)]"):format(SIGNATURE, SIGNATURE)
  local VALUE = ([==[[
    (val_definition %s "val" @context pattern: (_) @name ":"? @context type: (_)? @context.short)
    (var_definition %s "var" @context pattern: (_) @name ":"? @context type: (_)? @context.short)
    (val_declaration %s "val" @context name: (_) @name ("," @context name: (_) @name)* ":" @context type: (_) @context.short)
    (var_declaration %s "var" @context name: (_) @name ("," @context name: (_) @name)* ":" @context type: (_) @context.short)
  ]]==]):format(MODIFIERS, MODIFIERS, MODIFIERS, MODIFIERS)

  local function container(kind, head, section)
    return ([[
      (%s %s name: (_) @name type_parameters: (_)? @context extend: (_)? @context) @definition.%s
      (%s body: (template_body %s @definition.method))
      (%s body: (template_body %s @definition.field))
    ]]):format(kind, head, section, kind, FUNCTION, kind, VALUE)
  end

  return {
    import_separator = ".",

    doc_comments = { block_comment = { "/**" } },

    import_paths = function(text)
      return U.expand_import((text:match("^import%s+(.+)") or text):gsub(";%s*$", ""), ".")
    end,

    query = table.concat({
      "(import_declaration) @import @path",
      "(package_clause name: (_) @name) @definition.module",
      container("class_definition", MODIFIERS .. ' "case"? @context "class" @context', "class"),
      container("object_definition", MODIFIERS .. ' "case"? @context "object" @context', "class"),
      container("package_object", '"package" @context "object" @context', "class"),
      container("trait_definition", MODIFIERS .. ' "trait" @context', "trait"),
      FUNCTION .. " @definition.function",
      VALUE .. " @definition.constant",
      ([[(type_definition
        %s (opaque_modifier)? @context "type" @context name: (_) @name type_parameters: (_)? @context
        "="? @context type: (_)? @context) @definition.type]]):format(MODIFIERS),
      ([[(enum_definition
        %s "enum" @context name: (_) @name type_parameters: (_)? @context extend: (_)? @context
      ) @definition.type]]):format(MODIFIERS),
      [[(enum_definition body: (enum_body (enum_case_definitions
        [(simple_enum_case name: (_) @name) (full_enum_case name: (_) @name)] @definition.variant))
        (#set! unlimited "true"))]],
    }, "\n"),
  }
end
