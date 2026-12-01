return function(_U)
  return {
    import_separator = "/",

    query = [[
      (function_definition name: (_) @name) @definition.function
      ((variable_assignment name: (_) @name ["=" "+="] @context value: (_)? @context.short) @definition.constant
        (#match? @name "^[A-Z_]+$"))
    ]],
  }
end
