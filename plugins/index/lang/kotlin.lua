return function(_U)
  local SHOWN_MODIFIERS = [[(modifiers [
    (class_modifier) (function_modifier) (inheritance_modifier) (member_modifier)
    (platform_modifier) (property_modifier) (visibility_modifier)
  ]* @context)]]
  local MODIFIERS = SHOWN_MODIFIERS .. "?"
  local FUNCTION = ([[(function_declaration
    %s "fun" @context (type_parameters)? @context name: (_) @name
    (function_value_parameters) @context ":"? @context (type)? @context)]]):format(MODIFIERS)

  local function property(modifiers)
    return ([[(property_declaration
      %s ["val" "var"] @context (variable_declaration (identifier) @name ":"? @context (type)? @context))]]):format(
      modifiers
    )
  end
  local PROPERTY = property(MODIFIERS)
  local METHOD = FUNCTION .. " @definition.method"
  local FIELD = PROPERTY .. " @definition.field"
  local COMPANION = '(companion_object "companion" @context (class_body %s) (#set! unlimited "true"))'
  local MEMBERS = { METHOD, FIELD, COMPANION:format(METHOD), COMPANION:format(FIELD) }

  -- One pattern per member kind, each inside {container}'s {body}.
  local function members(container, body)
    local out = {}
    for _, member in ipairs(MEMBERS) do
      out[#out + 1] = ("(%s (%s %s))"):format(container, body, member)
    end
    return table.concat(out, "\n")
  end

  return {
    import_separator = ".",

    doc_comments = { multiline_comment = { "/**" } },

    import_prefixes = { "import%s+" },

    query = table.concat({
      "(import) @import @path",
      "(package_header (qualified_identifier) @name) @definition.module",
      ([[(class_declaration
        %s ["class" "interface"] @context name: (_) @name (type_parameters)? @context
        (primary_constructor (class_parameters) @context)? ":"? @context (delegation_specifiers)? @context
      ) @definition.class]]):format(MODIFIERS),
      members("class_declaration", "class_body"),
      members("class_declaration", "enum_class_body"),
      [[(class_declaration (enum_class_body (enum_entry (identifier) @name) @definition.variant)
        (#set! unlimited "true"))]],
      ([[(object_declaration
        %s "object" @context name: (_) @name ":"? @context (delegation_specifiers)? @context
      ) @definition.class]]):format(MODIFIERS),
      members("object_declaration", "class_body"),
      FUNCTION .. " @definition.function",
      ('(%s @definition.constant (#match? @name "^[A-Z_][A-Z0-9_]*$"))'):format(PROPERTY),
      ([[(%s @definition.constant (#match? @modifiers "\\bconst\\b"))]]):format(
        property(SHOWN_MODIFIERS .. " @modifiers")
      ),
      ([[(type_alias
        %s "typealias" @context type: (_) @name (type_parameters)? @context "=" @context (type) @context
      ) @definition.type]]):format(MODIFIERS),
    }, "\n"),
  }
end
