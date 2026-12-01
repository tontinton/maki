return function(_U)
  local IMPORT = "(builtin_function (builtin_identifier) @function (arguments (string) @path))"
  local IS_IMPORT = '(#eq? @function "@import")'
  local HEAD = '["const" "var"] @context . (identifier) @name'
  local FIELD = '(container_field name: _ @name ":"? @context type: (_)? @context) @definition.field'
  local VARIANT = "(container_field name: _ @name) @definition.variant"

  return {
    import_separator = "/",

    doc_comments = { comment = { "///" } },

    module_docs = { comment = { "//!" } },

    is_test_node = function(node, _source, _attrs)
      return node:type() == "test_declaration"
    end,

    query = table.concat({
      ("((variable_declaration %s) @import %s)"):format(IMPORT, IS_IMPORT),
      ("((using_namespace_declaration %s) @import %s)"):format(IMPORT, IS_IMPORT),
      ([[(variable_declaration %s "=" @context [
        (struct_declaration "struct" @context)
        (union_declaration "union" @context)
        (enum_declaration "enum" @context)
        (opaque_declaration "opaque" @context)
        (error_set_declaration "error" @context)
      ]) @definition.type]]):format(HEAD),
      ("(variable_declaration (struct_declaration %s))"):format(FIELD),
      ("(variable_declaration (union_declaration %s))"):format(FIELD),
      ("(variable_declaration (enum_declaration %s))"):format(VARIANT),
      "(variable_declaration (error_set_declaration (identifier) @name @definition.variant))",
      ([[((variable_declaration %s ":"? @context type: (_)? @context) @definition.constant @declaration
        (#not-match? @declaration "=\\s*@import\\(\"[^\"]*\"\\)\\s*;?$"))]]):format(HEAD),
      [[((function_declaration name: (_) @name (parameters) @context type: (_) @void) @definition.function
        (#eq? @void "void"))]],
      "(function_declaration name: (_) @name (parameters) @context type: (_) @context) @definition.function",
    }, "\n"),
  }
end
