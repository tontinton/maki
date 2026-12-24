return function(_U)
  return {
    import_separator = "/",
    query = [[
      ((function_definition name: (_) @name) @definition.function (#set! suffix "()"))
      ((variable_assignment
        name: (_) @name ["=" "+="] @context value: (_) @context.short (#match? @name "^[A-Z_]+$")
      ) @definition.constant (#set! spaced "true"))
      (variable_assignment name: (_) @name !value (#match? @name "^[A-Z_]+$")) @definition.constant
      ((declaration_command "export" @context (variable_assignment
        name: (_) @name ["=" "+="] @context value: (_) @context.short
      ) @definition.constant) (#set! spaced "true"))
      (declaration_command "export" @context (variable_assignment name: (_) @name !value) @definition.constant)
    ]],
  }
end
