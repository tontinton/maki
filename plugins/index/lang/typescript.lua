return function(U)
  local JSX_KINDS = {
    jsx_element = true,
    jsx_fragment = true,
    jsx_self_closing_element = true,
  }
  local VALUE_LENGTH = 60

  -- Raw JSX is mostly markup noise, so keep only the tag that gets rendered.
  local function jsx_summary(node, source)
    local self_closing = node:type() == "jsx_self_closing_element"
    -- A fragment carries no open tag node at all, so the name comes back empty
    -- and it renders as `<>...</>`, which is what we want anyway.
    local tag = self_closing and node or node:field("open_tag")[1]
    local name_node = tag and tag:field("name")[1]
    local name = name_node and U.get_text(name_node, source) or ""
    if self_closing then
      return "<" .. name .. " />"
    end
    return "<" .. name .. ">...</" .. name .. ">"
  end

  -- A declaration is listed with or without `export` in front of it.
  local function declaration(pattern, kind)
    return ('%s @definition.%s\n(export_statement "export" @context %s @definition.%s)'):format(
      pattern,
      kind,
      pattern,
      kind
    )
  end

  local function member(container, pattern)
    return ("(%s %s)\n(export_statement (%s %s))"):format(container, pattern, container, pattern)
  end

  local SIGNATURE = "name: (_) @name type_parameters: (_)? @context parameters: (_) @context return_type: (_)? @context"

  return {
    import_separator = "/",

    doc_comments = { comment = { "/**" } },

    render = {
      ["context.value"] = function(node, source)
        if JSX_KINDS[node:type()] then
          return jsx_summary(node, source)
        end
        return U.truncate(U.get_text(node, source), VALUE_LENGTH)
      end,
    },

    import_paths = function(text)
      return { { ((text:match("^import (.+)") or text):gsub(";%s*$", "")) } }
    end,

    query = table.concat({
      "(import_statement) @import @path",
      declaration("(class_declaration name: (_) @name)", "class"),
      member("class_declaration body:", ("(class_body (method_definition %s) @definition.method)"):format(SIGNATURE)),
      member(
        "class_declaration body:",
        "(class_body (public_field_definition name: (_) @name type: (_)? @context) @definition.field)"
      ),
      declaration(("(function_declaration %s)"):format(SIGNATURE), "function"),
      declaration('(interface_declaration "interface" @context name: (_) @name)', "type"),
      member(
        "interface_declaration body:",
        '(interface_body [(property_signature) (method_signature)] @context @definition.field) (#set! unlimited "true")'
      ),
      declaration(
        [[(type_alias_declaration
          "type" @context name: (_) @name type_parameters: (_)? @context "=" @context value: (_) @context.short)]],
        "type"
      ),
      declaration('(enum_declaration "enum" @context name: (_) @name)', "type"),
      declaration(
        [[(lexical_declaration "const" (variable_declarator
          name: (_) @name type: (_)? @context "="? @context value: (_)? @context.value))]],
        "constant"
      ),
    }, "\n"),
  }
end
