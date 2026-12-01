return function(U)
  local get_text = U.get_text

  local PARSE_ERROR = "cannot index .v source as V: parse errors; use read instead"
  local VISIBILITY = "(visibility_modifiers)? @context"
  local SIGNATURE = "name: (_) @name generic_parameters: (_)? @context signature: (_) @context"
  local IMPORT = "(import_declaration (import_spec (import_path) @path)) @import"
  local MEMBERS = ([[[
    (struct_field_declaration name: (_)? @name type: (_)? @context (embedded_definition)? @context)
    (interface_method_definition %s)
  ] @definition.field]]):format(SIGNATURE)

  local function field_text(node, field, source)
    local value = node:field(field)[1]
    return value and get_text(value, source) or nil
  end

  local function specs(declaration, keyword, definition)
    return ("(%s %s @context (%s name: (_) @name (plain_type)? @context) @definition.constant)"):format(
      declaration,
      keyword,
      definition
    )
  end

  local function container(declaration, keyword)
    return ("(%s %s %s @context name: (_) @name generic_parameters: (_)? @context) @definition.type\n(%s %s)"):format(
      declaration,
      VISIBILITY,
      keyword,
      declaration,
      MEMBERS
    )
  end

  return {
    import_separator = ".",

    -- `.v` is shared with verilog and coq, and a half-written V file looks just
    -- as foreign. A skeleton built from a broken tree is worse than none, so bail.
    validate_root = function(root)
      if root:has_error() then
        return PARSE_ERROR
      end
    end,

    doc_comments = { line_comment = {}, block_comment = {} },

    is_test_node = function(node, source, _attrs)
      if node:type() ~= "function_declaration" or node:field("receiver")[1] then
        return false
      end
      local name = field_text(node, "name", source)
      return name ~= nil and name:sub(1, 5) == "test_"
    end,

    query = table.concat({
      IMPORT,
      ("(import_list %s)"):format(IMPORT),
      specs("const_declaration", VISIBILITY .. ' "const"', "const_definition"),
      specs("global_var_declaration", '"__global"', "global_var_definition"),
      container("struct_declaration", '["struct" "union"]'),
      container("interface_declaration", '"interface"'),
      ('(enum_declaration %s "enum" @context name: (_) @name) @definition.type'):format(VISIBILITY),
      "(enum_declaration (enum_field_definition name: (_) @name) @definition.variant)",
      ([[(type_declaration
        %s "type" @context name: (_) @name generic_parameters: (_)? @context "=" @context type: (_) @context
      ) @definition.type]]):format(VISIBILITY),
      ("(function_declaration %s receiver: (_) @context %s) @definition.method"):format(VISIBILITY, SIGNATURE),
      ('(static_method_declaration %s static_receiver: (_) @context "." @context %s) @definition.method'):format(
        VISIBILITY,
        SIGNATURE
      ),
      ("(function_declaration %s %s) @definition.function"):format(VISIBILITY, SIGNATURE),
    }, "\n"),
  }
end
