return function(_U)
  local MODIFIER_KINDS = [[
    (visibility_modifier) (function_modifier) (member_modifier) (mutation_modifier) (property_modifier)
    (inheritance_modifier) (ownership_modifier) (property_behavior_modifier)
  ]]
  local MODIFIERS = ("(modifiers [%s] @context)?"):format(MODIFIER_KINDS)
  local HEADER = [[ . (_) @name [":" "," (type_parameters) (inheritance_specifier)]? @context ]]
  local SIGNATURE = [[
      (type_parameters) @context "(" @context (parameter) @context "," @context ")" @context "async" @context
      (throws) @context (throws_clause) @context "=" @context default_value: _ @context.short
      "->" @context return_type: _ @context
  ]]
  -- Tree-sitter checks each child step of a pattern against the grammar when
  -- it compiles, and for functions a chain of optional steps took seconds.
  -- One alternation of single children takes milliseconds, and its matches add
  -- up to the same pieces. Only `modifiers` holds modifiers, but naming it in
  -- the alternation is slow again.
  local PIECES = ("(_ [%s] @context) SIGNATURE"):format(MODIFIER_KINDS)
  local FUNCTION = ([[(%%s [%s "func" @context name: _ @name])]]):format(PIECES)
  local INITIALIZER = ([[(init_declaration [%s "init" @name "?" @context (bang) @context])]]):format(PIECES)
  local PROPERTY = [[
    (property_declaration
      MODIFIERS (value_binding_pattern %s) @context [name: (pattern) "," (type_annotation)] @name)
  ]]

  return {
    import_separator = ".",
    query = ([[
      ([(comment) (multiline_comment)] @doc (#match? @doc "^(///|/\\*\\*)"))

      (import_declaration (identifier) @path) @import

      (class_declaration MODIFIERS declaration_kind: ["class" "actor"] @context HEADER) @definition.class
      (class_declaration
        MODIFIERS "indirect"? @context declaration_kind: ["struct" "enum"] @context HEADER) @definition.type
      (class_declaration MODIFIERS declaration_kind: "extension" @context HEADER) @definition.impl
      (class_declaration (_ FUNCTION @definition.method))
      (class_declaration (class_body INITIALIZER @definition.method))
      (class_declaration (class_body PROPERTY @definition.field) (#set! ranged "true"))
      (class_declaration
        (enum_class_body (enum_entry) @context @definition.variant)
        (#set! ranged "true") (#set! kept "true"))

      (protocol_declaration MODIFIERS declaration_kind: "protocol" @context HEADER) @definition.trait
      (protocol_declaration (protocol_body [
        PROTOCOL_FUNCTION @definition.method
        ((protocol_property_declaration MODIFIERS name: (pattern) @name (type_annotation)? @context)
          @definition.field (#set! ranged "true"))
      ]))

      FUNCTION @definition.function
      CONSTANT @definition.constant
      (typealias_declaration
        MODIFIERS "typealias" @context . (_) @name (type_parameters)? @context "=" @context . (_) @context
      ) @definition.type
    ]]):gsub("PROTOCOL_FUNCTION", FUNCTION:format("protocol_function_declaration")):gsub(
      "FUNCTION",
      FUNCTION:format("function_declaration")
    ):gsub("INITIALIZER", INITIALIZER):gsub("PROPERTY", PROPERTY:format("")):gsub(
      "CONSTANT",
      PROPERTY:format('"let"')
    ):gsub("SIGNATURE", SIGNATURE):gsub("HEADER", HEADER):gsub("MODIFIERS", MODIFIERS),
  }
end
