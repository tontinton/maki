return function(_U)
  local WITH_PARAMETERS = [[
    [
      (method name: (_) @name parameters: (_) @context)
      (singleton_method object: (_) @context "." @context name: (_) @name parameters: (_) @context)
    ] @definition.%s
  ]]
  local WITHOUT_PARAMETERS = [[
    ([
      (method name: (_) @name !parameters)
      (singleton_method object: (_) @context "." @context name: (_) @name !parameters)
    ] @definition.%s (#set! suffix "()"))
  ]]

  return {
    import_separator = "/",
    -- What a module holds is declared like the top level, however deep it is.
    scopes = { module = true, body_statement = true },
    query = ([[
      (comment) @doc

      (call
        method: (identifier) @_method arguments: (argument_list (string) @path)
        (#match? @_method "^require(_relative)?$")) @import

      (module name: (_) @name) @definition.module
      (class name: (_) @name superclass: (_)? @context) @definition.class
      (class body: (body_statement %s))
      (class body: (body_statement %s))
      %s
      %s

      (assignment
        left: (_) @name "=" @context right: (_) @context.short (#match? @name "^[A-Z]")) @definition.constant
    ]]):format(
      WITH_PARAMETERS:format("method"),
      WITHOUT_PARAMETERS:format("method"),
      WITH_PARAMETERS:format("function"),
      WITHOUT_PARAMETERS:format("function")
    ),
  }
end
