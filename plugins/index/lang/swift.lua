return function(_U)
  local MODIFIERS = [[(modifiers [
    (visibility_modifier) (function_modifier) (member_modifier) (mutation_modifier) (property_modifier)
    (inheritance_modifier) (ownership_modifier) (property_behavior_modifier)
  ]* @context)?]]
  local INHERITANCE = '(type_parameters)? @context ":"? @context [(inheritance_specifier) ","]* @context'
  local PARAMETERS = [[(type_parameters)? @context "(" @context
    [(attribute) @context (parameter) @context "=" @context default_value: (_) @context.short "," @context]*
    ")" @context "async"? @context [(throws) (throws_clause)]? @context]]
  local SIGNATURE = ('%s "func" @context . name: _ @name %s ("->" @context . (_) @context)?'):format(
    MODIFIERS,
    PARAMETERS
  )
  -- A wildcard node told apart by its keyword: tree-sitter analyses every named node with children
  -- against the grammar when it compiles the query, which takes seconds for these.
  local FUNCTION = ("(_ %s)"):format(SIGNATURE)
  local INIT = ('(_ %s "init" @name ["?" (bang)]? @context %s)'):format(MODIFIERS, PARAMETERS)

  local function property(binding)
    return ("(property_declaration %s %s @context name: (pattern) @name (type_annotation)? @context)"):format(
      MODIFIERS,
      binding
    )
  end

  local function declaration(node, keyword, kind)
    return ("(%s %s declaration_kind: %s @context name: (_) @name %s) @definition.%s"):format(
      node,
      MODIFIERS,
      keyword,
      INHERITANCE,
      kind
    )
  end

  local function method(body, pattern)
    return ("(class_declaration body: (%s %s @definition.method))"):format(body, pattern)
  end

  return {
    import_separator = ".",

    doc_comments = { comment = { "///", "/**" }, multiline_comment = { "///", "/**" } },

    query = table.concat({
      "(import_declaration (identifier) @path) @import",
      declaration("class_declaration", '["class" "actor"]', "class"),
      declaration("class_declaration", '["struct" "enum"]', "type"),
      declaration("class_declaration", '"extension"', "impl"),
      declaration("protocol_declaration", '"protocol"', "trait"),
      method("class_body", FUNCTION),
      method("enum_class_body", FUNCTION),
      method("class_body", INIT),
      method("enum_class_body", INIT),
      ("(class_declaration body: (class_body %s @definition.field))"):format(property("(value_binding_pattern)")),
      [[(class_declaration body: (enum_class_body (enum_entry name: (_) @name @definition.variant))
        (#set! unlimited "true"))]],
      ("(protocol_declaration body: (protocol_body %s @definition.method))"):format(FUNCTION),
      ([[(protocol_declaration body: (protocol_body (protocol_property_declaration
        %s name: (pattern) @name (type_annotation)? @context) @definition.field))]]):format(MODIFIERS),
      ("(source_file %s @definition.function)"):format(FUNCTION),
      property('(value_binding_pattern mutability: "let")') .. " @definition.constant",
      ([[(typealias_declaration
        %s "typealias" @context . name: (_) @name (type_parameters)? @context "=" @context . (_) @context
      ) @definition.type]]):format(MODIFIERS),
    }, "\n"),
  }
end
