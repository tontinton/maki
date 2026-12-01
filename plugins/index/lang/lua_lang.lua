return function(_U)
  local REQUIRE = "(function_call name: (identifier) @function arguments: (arguments (string content: (_) @path)))"
  local IS_REQUIRE = '(#eq? @function "require")'

  return {
    import_separator = ".",

    doc_comments = { comment = { "---" } },

    query = ([[
      (%s @import %s)
      ((variable_declaration (assignment_statement (expression_list %s))) @import %s)
      (function_declaration name: (_) @name parameters: (_) @context) @definition.function
      ((variable_declaration (assignment_statement
        (variable_list . (_) @name .) "=" @context (expression_list . (_) @context.short))) @definition.constant
        (#match? @name "^[A-Z_]+$") (#not-match? @context.short "^require\\s*\\(?\\s*[\"'][^\"']*[\"']\\s*\\)?$"))
    ]]):format(REQUIRE, IS_REQUIRE, REQUIRE, IS_REQUIRE),
  }
end
