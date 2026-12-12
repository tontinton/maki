return function(_U)
  local INCLUDE_SEPARATOR = "[^/]+"
  local NAMESPACE_SEPARATOR = "[^:]+"
  local FUNCTION = "(function_declarator declarator: (_) @name parameters: (_) @context)"
  local POINTER = '(pointer_declarator "*" @context declarator: %s)'
  local REFERENCE = '(reference_declarator ["&" "&&"] @context %s)'
  local DECLARATORS = table.concat({
    FUNCTION,
    POINTER:format(FUNCTION),
    REFERENCE:format(FUNCTION),
    POINTER:format(POINTER:format(FUNCTION)),
    POINTER:format(REFERENCE:format(FUNCTION)),
  }, " ")
  local DECLARED = ("(declaration type: (_)? @context declarator: [ %s ])"):format(DECLARATORS)
  local DEFINED = ("(function_definition type: (_)? @context declarator: [ %s ])"):format(DECLARATORS)
  local DEFINED_OTHERWISE = "(function_definition type: (_)? @context declarator: (_) @name)"
  local MEMBERS = {
    ("[ %s %s ] @definition.method"):format(DEFINED, DECLARED),
    DEFINED_OTHERWISE .. " @definition.method",
    '(field_declaration [_ (ERROR)] @context (#not-eq? @context ";")) @definition.field (#set! ranged "true")',
  }
  local RECORDS = {
    { keyword = "class", kind = "@definition.class" },
    { keyword = "struct", kind = "@definition.type" },
  }
  local RECORD = '(%s_specifier "%s" @context name: (_) @name (base_class_clause)? @context)'
  local BODY = "(%s_specifier body: (field_declaration_list %s))"
  local TEMPLATE = '(template_declaration parameters: (_) @context %s (#set! prefix "template"))'
  local TEMPLATE_BODY = "(template_declaration %s)"

  local records = {}
  for _, record in ipairs(RECORDS) do
    local declared = RECORD:format(record.keyword, record.keyword)
    table.insert(records, declared .. record.kind)
    table.insert(records, TEMPLATE:format(declared) .. record.kind)
    for _, member in ipairs(MEMBERS) do
      local body = BODY:format(record.keyword, member)
      table.insert(records, body)
      table.insert(records, TEMPLATE_BODY:format(body))
    end
  end

  return {
    import_separator = "::",
    scopes = {
      namespace_definition = true,
      declaration_list = true,
      linkage_specification = true,
      preproc_ifdef = true,
      preproc_if = true,
    },

    import_paths = function(text)
      local include = text:match('^[<"](.*)[>"]$')
      local path = {}
      for part in (include or text):gmatch(include and INCLUDE_SEPARATOR or NAMESPACE_SEPARATOR) do
        path[#path + 1] = part
      end
      return { path }
    end,

    query = ([[
      ((comment) @doc (#match? @doc "^(/\\*\\*|///)"))

      (preproc_include path: (_) @path) @import
      (using_declaration [(identifier) (qualified_identifier)] @path) @import

      (namespace_definition name: (_) @name) @definition.module
      ((namespace_definition !name) @definition.module (#set! prefix "(anonymous)"))

      (preproc_def name: (_) @name value: (_)? @context.short (#set! short "40")) @definition.constant
      (preproc_function_def name: (_) @name value: (_)? @context.short (#set! short "40")) @definition.constant

      %s
      (enum_specifier "enum" @context name: (_) @name body: (_)) @definition.type
      ((enum_specifier !name "enum" @context body: (_)) @definition.type (#set! suffix " (anonymous)"))
      (enum_specifier body: (enumerator_list (enumerator name: (_) @name) @definition.variant) (#set! kept "true"))

      %s @definition.function
      %s @definition.function
      %s @definition.function
      %s @definition.function
      %s @definition.function

      (type_definition "typedef" @context type: (_) @context [declarator: (_) ","] @name) @definition.type
      (alias_declaration "using" @context name: (_) @name "=" @context type: (_) @context) @definition.type
    ]]):format(
      table.concat(records, "\n"),
      DEFINED,
      DECLARED,
      TEMPLATE:format(("[ %s %s ]"):format(DEFINED, DECLARED)),
      DEFINED_OTHERWISE,
      TEMPLATE:format(DEFINED_OTHERWISE)
    ),
  }
end
