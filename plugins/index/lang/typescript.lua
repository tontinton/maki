return function(U)
  local JSX_ELEMENT = "jsx_element"
  local JSX_SELF_CLOSING = "jsx_self_closing_element"
  local SIGNATURE = "type_parameters: (_)? @context parameters: (_) @context return_type: (_)? @context"
  local EXPORTED = '(export_statement "export" @context %s)'
  local EXPORTED_MEMBER = "(export_statement %s)"
  local DECLARATIONS = {
    "(class_declaration name: (_) @name) @definition.class",
    "(function_declaration name: (_) @name " .. SIGNATURE .. ") @definition.function",
    '(interface_declaration "interface" @context name: (_) @name) @definition.type',
    [[(type_alias_declaration
      "type" @context name: (_) @name "=" @context value: (_) @context.short (#set! short "80")) @definition.type]],
    '(enum_declaration "enum" @context name: (_) @name) @definition.type',
    [[(lexical_declaration kind: "const" . (variable_declarator
      name: (_) @name type: (_)? @context "="? @context value: (_)? @context.short)) @definition.constant]],
  }
  local MEMBERS = {
    ([[(class_declaration body: (class_body
      (method_definition name: (_) @name "?"? @context %s) @definition.method))]]):format(SIGNATURE),
    [[(class_declaration body: (class_body
      (public_field_definition name: (_) @name) @definition.field)) (#set! ranged "true")]],
    [[(interface_declaration body: (interface_body
      [(property_signature) (method_signature)] @context @definition.field)) (#set! kept "true")]],
  }

  -- Raw JSX is mostly markup noise, so keep only the tag that gets rendered.
  -- The typescript grammar has no JSX nodes, so the query cannot name them.
  local function jsx_summary(node, source)
    local kind = node:type()
    if kind ~= JSX_ELEMENT and kind ~= JSX_SELF_CLOSING then
      return nil
    end
    -- A fragment's open tag has no name, so it renders as `<>...</>`.
    local tag = kind == JSX_ELEMENT and node:field("open_tag")[1] or node
    local name_node = tag:field("name")[1]
    local name = name_node and U.get_text(name_node, source) or ""
    return kind == JSX_ELEMENT and ("<" .. name .. ">...</" .. name .. ">") or ("<" .. name .. " />")
  end

  local patterns = { [[((comment) @doc (#match? @doc "^/\\*\\*"))]], "(import_statement) @import @path" }
  for _, group in ipairs({ { EXPORTED, DECLARATIONS }, { EXPORTED_MEMBER, MEMBERS } }) do
    local wrapper = group[1]
    for _, declaration in ipairs(group[2]) do
      local node, rest = declaration:match("^(%b())(.*)$")
      patterns[#patterns + 1] = "(" .. declaration .. ")"
      patterns[#patterns + 1] = "(" .. wrapper:format(node) .. rest .. ")"
    end
  end

  return {
    import_separator = "/",
    summaries = { ["context.short"] = jsx_summary },
    -- An import shows as everything after the keyword, as one path.
    import_paths = function(text)
      return { { U.compact_ws(text:match("^import%s*(.-);?%s*$")) } }
    end,
    query = table.concat(patterns, "\n"),
  }
end
