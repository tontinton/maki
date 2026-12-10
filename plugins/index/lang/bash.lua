return function(_U)
  return {
    import_separator = "/",
    query = [[
      ((function_definition name: (_) @name) @definition.function (#set! suffix "()"))
      ((variable_assignment
        name: (_) @name ["=" "+="] @context value: (_) @context.short (#match? @name "^[A-Z_]+$")
      ) @definition.constant (#set! spaced "true"))
      (variable_assignment name: (_) @name !value (#match? @name "^[A-Z_]+$")) @definition.constant
    ]],
  }
end
