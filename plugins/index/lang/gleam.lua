return function(U)
  local compact_ws = U.compact_ws

  local SEPARATOR = "/"

  return {
    import_separator = SEPARATOR,

    -- The names an import brings in and its alias are one line under the module, not paths of their own.
    import_paths = function(text)
      local module, rest = text:match("^import%s+([^%s%.]*)(.*)$")
      local path = module ~= "" and maki.split(module, SEPARATOR) or {}
      local names = rest:match("^%.%s*{%s*(.-)[%s,]*}")
      local alias = rest:match("as%s+([%w_]+)%s*$")
      local label = names and names ~= "" and compact_ws(names:gsub("%f[%a]type%s+", "")) or nil
      if alias then
        label = (label and label .. " " or "") .. "as " .. alias
      end
      path[#path + 1] = label
      return { path }
    end,

    query = [[
      (attribute) @attribute
      (statement_comment) @doc
      (module_comment) @doc.module

      (import) @import @path

      (constant "const" @context name: (_) @name ":"? @context type: (_)? @context) @definition.constant

      (function
        "fn" @context name: (_) @name parameters: (_) @context "->"? @context return_type: (_)? @context
      ) @definition.function
      (external_function
        "external" @context "fn" @context name: (_) @name parameters: (_) @context
        "->" @context return_type: (_) @context) @definition.function

      (type_definition (opacity_modifier)? @context "type" @context (type_name) @name) @definition.type
      (type_definition (data_constructors (data_constructor name: (_) @name) @definition.variant))
      (type_alias "type" @context (type_name) @name) @definition.type
      (external_type "external"? @context "type" @context (type_name) @name) @definition.type
    ]],
  }
end
