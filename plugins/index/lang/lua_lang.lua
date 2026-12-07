return function(_U)
  local REQUIRE = [[
    (function_call
      name: (identifier) @_callee arguments: (arguments (string) @path) (#eq? @_callee "require")) @import
  ]]
  local REQUIRE_OF_STRING = [[^require\\s*\\(?\\s*(\"[^\"]*\"|'[^']*'|\\[=*\\[.*\\]=*\\])\\s*\\)?$]]

  return {
    import_separator = ".",
    query = ([[
      ((comment) @doc (#match? @doc "^---"))

      %s
      (variable_declaration (assignment_statement (expression_list %s)))

      (function_declaration name: (_) @name parameters: (_) @context) @definition.function
      (variable_declaration (assignment_statement
        (variable_list . (identifier) @name .) "=" @context (expression_list . (_) @context.short)
      ) (#match? @name "^[A-Z_]+$") (#not-match? @context.short "%s")) @definition.constant
    ]]):format(REQUIRE, REQUIRE, REQUIRE_OF_STRING),
  }
end
