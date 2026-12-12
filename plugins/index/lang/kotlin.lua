return function(_U)
  local MODIFIER = [[
    [
      (class_modifier) (member_modifier) (function_modifier) (property_modifier) (visibility_modifier)
      (inheritance_modifier) (parameter_modifier) (platform_modifier)
    ]
  ]]
  local MODIFIERS = ("(modifiers %s? @context)?"):format(MODIFIER)
  local CONST = ("(modifiers %s* @context (property_modifier) @context %s* @context)"):format(MODIFIER, MODIFIER)
  local RECEIVER = [=[ [(user_type) (parenthesized_type) (nullable_type)]? @context "."? @context ]=]
  local FUNCTION = [[
    (function_declaration
      MODIFIERS "fun" @context (type_parameters)? @context RECEIVER name: (_) @name
      (function_value_parameters) @context ":"? @context (type)? @context)
  ]]
  local PROPERTY = [[
    (property_declaration
      %s ["val" "var"] @context RECEIVER
      (variable_declaration (identifier) @name ":"? @context (type)? @context))
  ]]
  local UNCOUNTED = [[(#set! kept "true")]]
  local MEMBERS = [[
    ((DECLARATION (BODY PROPERTY @definition.field)) (#set! ranged "true") %s)
    ((DECLARATION (BODY [
      FUNCTION @definition.method
      (companion_object "companion" @name) @definition.group
      (companion_object (class_body [ FUNCTION @definition.method PROPERTY @definition.field ]))
    ])) (#set! ranged "true"))
  ]]

  local function members(declaration, body, uncounted)
    return (MEMBERS:format(uncounted):gsub("DECLARATION", declaration):gsub("BODY", body))
  end

  return {
    import_separator = ".",
    query = ([[
      ((block_comment) @doc (#match? @doc "^/\\*\\*"))

      (import (qualified_identifier) @path.prefix "*" @path) @import
      (import (qualified_identifier) @path) @import
      (package_header (qualified_identifier) @name) @definition.module

      (class_declaration
        MODIFIERS "fun"? @context ["class" "interface"] @context name: (_) @name (type_parameters)? @context
        (primary_constructor)? @context ":"? @context (delegation_specifiers)? @context) @definition.class
      (class_declaration (enum_class_body (enum_entry (identifier) @name) @definition.variant) (#set! kept "true"))
      (object_declaration
        MODIFIERS "object" @context name: (_) @name ":"? @context (delegation_specifiers)? @context
      ) @definition.class
      %s %s %s

      FUNCTION @definition.function
      (PROPERTY @definition.constant (#match? @name "^[A-Z_][A-Z0-9_]*$"))
      CONSTANT @definition.constant
      (type_alias
        MODIFIERS "typealias" @context type: (_) @name (type_parameters)? @context "=" @context (type) @context
      ) @definition.type
    ]])
      :format(
        members("class_declaration", "class_body", ""),
        members("class_declaration", "enum_class_body", UNCOUNTED),
        members("object_declaration", "class_body", "")
      )
      :gsub("FUNCTION", FUNCTION)
      :gsub("PROPERTY", PROPERTY:format(MODIFIERS))
      :gsub("CONSTANT", PROPERTY:format(CONST))
      :gsub("MODIFIERS", MODIFIERS)
      :gsub("RECEIVER", RECEIVER),
  }
end
