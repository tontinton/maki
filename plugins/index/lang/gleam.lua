return function(U)
  local SIGNATURE = '"fn" @context name: (_) @name parameters: (_) @context "->"? @context return_type: (_)? @context'

  return {
    import_separator = "/",

    doc_comments = { statement_comment = {} },

    module_docs = { module_comment = {} },

    is_attr = function(node)
      return node:type() == "attribute"
    end,

    import_paths = function(text)
      local module, names, alias = U.compact_ws(text):match("^import ([^%s%.]+)%.?{?([^}]*)}?%s*(.*)$")
      local path = U.simple_import_path(module, {}, "/")
      path[#path + 1] = (names:gsub(",%s*$", "") .. " " .. alias):match("^%s*(.-)%s*$"):match(".+")
      return { path }
    end,

    query = ([[
      (import) @import @path
      (constant "const" @context name: (_) @name ":"? @context type: (_)? @context) @definition.constant
      (function %s) @definition.function
      (external_function "external" @context %s) @definition.function
      (type_definition (opacity_modifier)? @context "type" @context (type_name) @name) @definition.type
      (type_definition (data_constructors (data_constructor name: (_) @name) @definition.variant))
      (type_alias "type" @context . (type_name) @name) @definition.type
      (external_type "external"? @context "type" @context (type_name) @name) @definition.type
    ]]):format(SIGNATURE, SIGNATURE),
  }
end
