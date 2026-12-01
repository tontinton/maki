return function(U)
  local ANONYMOUS = "(anonymous)"
  local RECORDS = { "class", "struct", "union" }
  local DEFINITION = "(function_definition type: (_)? @context declarator: (_) @context)"

  local function prototype(callee)
    local declarator = ("(function_declarator %s)"):format(callee)
    return ("[%s (pointer_declarator declarator: %s) (reference_declarator %s)]"):format(
      declarator,
      declarator,
      declarator
    )
  end

  local DECLARATION = ("(declaration type: (_)? @context declarator: %s @context)"):format(prototype(""))
  -- A member like `int (*callback)(int)` declares a pointer to a function, which is a field.
  local METHOD_DECLARATION = ([[(field_declaration declarator: %s) @context.field @definition.method
    (#not-match? @callee "^\\(")]]):format(prototype("declarator: (_) @callee"))

  -- A declaration is listed with or without a template header in front of it.
  local function declaration(pattern, kind)
    return ('%s @definition.%s\n(template_declaration "template" @context parameters: (_) @context %s) @definition.%s'):format(
      pattern,
      kind,
      pattern,
      kind
    )
  end

  local function member(pattern)
    local out = {}
    for _, record in ipairs(RECORDS) do
      local body = ("(%s_specifier body: (field_declaration_list %s))"):format(record, pattern)
      out[#out + 1] = ("%s\n(template_declaration %s)"):format(body, body)
    end
    return table.concat(out, "\n")
  end

  local function record(keyword, kind)
    return declaration(
      ('(%s_specifier "%s" @context name: (_) @name (base_class_clause)? @context)'):format(keyword, keyword),
      kind
    )
  end

  return {
    import_separator = "::",
    transparent = {
      linkage_specification = true,
      preproc_ifdef = true,
      preproc_if = true,
      declaration_list = true,
      namespace_definition = true,
    },

    doc_comments = { comment = { "/**", "///" } },

    render = {
      ["context.field"] = function(node, source)
        return (U.get_text(node, source):gsub(";%s*$", ""))
      end,
      ["context.anonymous"] = function()
        return ANONYMOUS
      end,
    },

    import_paths = function(text)
      local include = text:match('^["<](.-)[">]$')
      return { U.simple_import_path(include or text, {}, include and "/" or ":") }
    end,

    query = table.concat({
      "(preproc_include path: (_) @path) @import",
      "(using_declaration [(identifier) (qualified_identifier)] @path) @import",
      "(namespace_definition name: (_) @name) @definition.module",
      '(namespace_definition "namespace" @context.anonymous) @definition.module',
      record("class", "class"),
      record("struct", "type"),
      member(DEFINITION .. " @definition.method"),
      member(DECLARATION .. " @definition.method"),
      member(METHOD_DECLARATION),
      member("(field_declaration) @context.field @definition.field"),
      [[(enum_specifier "enum" @context name: (_)? @name body: (_)) @definition.type]],
      '(enum_specifier body: (enumerator_list (enumerator name: (_) @name) @definition.variant) (#set! unlimited "true"))',
      declaration(DEFINITION, "function"),
      declaration(DECLARATION, "function"),
      [[(preproc_def name: (_) @name value: (_)? @context.short) @definition.constant]],
      [[(preproc_function_def
        name: (_) @name parameters: (_) @context value: (_)? @context.short) @definition.constant]],
      '(type_definition "typedef" @context type: (_) @context declarator: (_) @context) @definition.type',
      '(alias_declaration "using" @context name: (_) @name "=" @context type: (_) @context) @definition.type',
    }, "\n"),
  }
end
