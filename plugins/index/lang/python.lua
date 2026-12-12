return function(_U)
  local SIGNATURE = [[name: (_) @name parameters: (_) @context "->"? @context return_type: (_)? @context]]
  local METHODS = ([[
    body: (block [
      (function_definition %s) @definition.method
      (decorated_definition
        (decorator) @context @definition.field
        definition: (function_definition) (#set! kept "true"))
      (decorated_definition definition: (function_definition %s) @definition.method)
    ])
  ]]):format(SIGNATURE, SIGNATURE)

  return {
    import_separator = ".",
    query = ([[
      ((expression_statement . (string) @_text) @doc.module (#match? @_text "^\"\"\""))

      (import_statement name: (_) @path) @import
      (import_from_statement module_name: (_) @path.prefix name: (_) @path) @import
      (import_from_statement module_name: (_) @path.prefix (wildcard_import) @path) @import

      (class_definition name: (_) @name) @definition.class
      (class_definition %s)
      (decorated_definition definition: (class_definition name: (_) @name)) @definition.class
      (decorated_definition definition: (class_definition %s))

      (function_definition %s) @definition.function
      (decorated_definition definition: (function_definition %s)) @definition.function

      (expression_statement (assignment
        left: (identifier) @name "="? @context right: (_)? @context.short
      ) (#match? @name "^[A-Z_]+$")) @definition.constant
    ]]):format(METHODS, METHODS, SIGNATURE, SIGNATURE),
  }
end
