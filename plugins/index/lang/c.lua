return function(U)
  local FUNCTION = "(function_declarator declarator: (_) @name parameters: (_) @context)"
  local POINTER = '(pointer_declarator "*" @context declarator: %s)'
  local POINTER_DEPTH = 3
  local TAGGED = [==[[
    (struct_specifier "struct" @context name: (_)? @name)
    (union_specifier "union" @context name: (_)? @name)
    (enum_specifier "enum" @context name: (_)? @name)
  ]]==]
  local FIELDS = "(%s body: (field_declaration_list (field_declaration) @context.field @definition.field))"
  local MEMBERS = {
    FIELDS:format("struct_specifier"),
    FIELDS:format("union_specifier"),
    '(enum_specifier body: (enumerator_list (enumerator name: (_) @name) @definition.variant) (#set! unlimited "true"))',
  }

  local function members(wrapper)
    local out = {}
    for _, member in ipairs(MEMBERS) do
      out[#out + 1] = wrapper:format(member)
    end
    return table.concat(out, "\n")
  end

  -- One pattern per number of `*` in front of the name, since a query cannot
  -- say "at any depth".
  local function functions(node)
    local out = {}
    local declarator = FUNCTION
    for _ = 0, POINTER_DEPTH do
      out[#out + 1] = ("(%s type: (_) @context declarator: %s) @definition.function"):format(node, declarator)
      declarator = POINTER:format(declarator)
    end
    return table.concat(out, "\n")
  end

  return {
    import_separator = "/",
    transparent = { preproc_ifdef = true, preproc_if = true, linkage_specification = true, declaration_list = true },

    doc_comments = { comment = { "/**", "///" } },

    render = {
      ["context.field"] = function(node, source)
        return (U.get_text(node, source):gsub(";%s*$", ""))
      end,
    },

    import_paths = function(text)
      return { U.simple_import_path(text:gsub("[<>\"']", ""), {}, "/") }
    end,

    query = table.concat({
      "(preproc_include path: (_) @path) @import",
      "(preproc_def name: (_) @name value: (_)? @context.short) @definition.constant",
      "(preproc_function_def name: (_) @name parameters: (_) @context) @definition.macro",
      functions("function_definition"),
      functions("declaration"),
      TAGGED .. " @definition.type",
      members("%s"),
      ('(type_definition "typedef" @context type: %s declarator: (_) @context) @definition.type'):format(TAGGED),
      members("(type_definition type: %s)"),
      '(type_definition "typedef" @context type: (_) @context declarator: (_) @context) @definition.type',
    }, "\n"),
  }
end
