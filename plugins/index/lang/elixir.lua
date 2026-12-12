return function(_U)
  local IMPORT = [[
    (call
      target: (identifier) @import.keyword (arguments . (_) @path)
      (#match? @import.keyword "^(alias|import|require|use)$")) @import
  ]]
  local FUNCTION = [[
    (call
      target: (identifier) @context (arguments . [(call) (identifier) (binary_operator)] @name)
      (#match? @context "^defp?$")) @definition.%s
  ]]
  local MODULE_BODY = [[(call target: (identifier) @_module (#eq? @_module "defmodule") (do_block %s))]]

  return {
    import_separator = ".",
    query = ([[
      (comment) @doc
      ((unary_operator
        operator: "@" operand: [(identifier) @_name (alias) @_name (call target: (_) @_name)]
      ) @doc (#match? @_name "^(doc|moduledoc|typedoc|spec)$"))

      %s
      %s

      (call
        target: (identifier) @context (arguments . (_) @name) (#eq? @context "defmodule")) @definition.class
      %s
      %s

      ((unary_operator
        operator: "@" @context operand: [(identifier) @name (alias) @name (call target: (_) @name)]
      ) @definition.constant (#match? @name "^[A-Z]"))
    ]]):format(
      IMPORT,
      MODULE_BODY:format(IMPORT),
      MODULE_BODY:format(FUNCTION:format("method")),
      FUNCTION:format("function")
    ),
  }
end
