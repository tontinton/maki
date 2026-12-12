return function(_U)
  local TEST = "test_declaration"
  local IMPORTED = [[
    (builtin_function (builtin_identifier) @_function (arguments . (string) @path)) (#eq? @_function "@import")
  ]]
  local NAMED = '["const" "var"] . (identifier) @name'
  local FIELDS = '(container_field name: (_) @name ":"? @context type: (_)? @context) @definition.field'

  return {
    import_separator = "/",

    is_test_node = function(node)
      return node:type() == TEST
    end,

    query = ([[
      ((comment) @doc (#match? @doc "^///"))
      ((comment) @doc.module (#match? @doc.module "^//!"))

      (variable_declaration IMPORTED) @import
      (using_namespace_declaration IMPORTED) @import

      ((variable_declaration NAMED (struct_declaration)) @definition.type (#set! prefix "struct "))
      ((variable_declaration NAMED (union_declaration)) @definition.type (#set! prefix "union "))
      ((variable_declaration NAMED (enum_declaration)) @definition.type (#set! prefix "enum "))
      ((variable_declaration NAMED (error_set_declaration)) @definition.type (#set! prefix "error "))
      ((variable_declaration NAMED (opaque_declaration)) @definition.type (#set! prefix "opaque "))
      (variable_declaration [
        (struct_declaration FIELDS)
        (union_declaration FIELDS)
        (enum_declaration (container_field name: (_) @name) @definition.variant)
        (error_set_declaration (identifier) @name @definition.variant)
      ])

      ((variable_declaration
        ["const" "var"] @context . (identifier) @name ":"? @context type: (_)? @context
      ) @definition.constant @_declaration
        (#not-match? @_declaration "=\\s*@import\\(\\s*\"[^\"]*\"\\s*\\)\\s*;$"))

      ((function_declaration
        name: (_) @name (parameters) @context type: (_) @context @_return) @definition.function
        (#not-eq? @_return "void"))
      (function_declaration name: (_) @name (parameters) @context) @definition.function
    ]]):gsub("%u+", { IMPORTED = IMPORTED, NAMED = NAMED, FIELDS = FIELDS }),
  }
end
