return function(U)
  local get_text = U.get_text

  local PARSE_ERROR = "cannot index .v source as V: parse errors; use read instead"
  local TEST_PREFIX = "test_"

  -- `const (...)` and `__global (...)` hold many definitions under one node. The
  -- first one starts at the group's line, so the opening line, and any attribute
  -- above it, stay inside the reported range.
  local SPECS = [[
    (DECLARATION
      KEYWORD . ["(" (line_comment) (block_comment)]* . (DEFINITION name: (_) @name (plain_type)? @context) @KIND
    ) @start
    (DECLARATION KEYWORD (DEFINITION name: (_) @name (plain_type)? @context) @KIND)
  ]]
  local FIELD = [[
    (struct_field_declaration name: (_) @name type: (_) @context)
    (struct_field_declaration name: (_) @name !type)
    (struct_field_declaration (embedded_definition) @name)
  ]]
  local SIGNATURE = "name: (_) @name generic_parameters: (_)? @context signature: (_) @context"

  local function specs(declaration, keyword, definition, kind)
    local names = { DECLARATION = declaration, KEYWORD = keyword, DEFINITION = definition, KIND = kind }
    return (SPECS:gsub("%u+", names))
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

    is_test_node = function(node, source, _attrs)
      if node:type() ~= "function_declaration" or node:field("receiver")[1] then
        return false
      end
      local name = node:field("name")[1]
      return name ~= nil and get_text(name, source):sub(1, #TEST_PREFIX) == TEST_PREFIX
    end,

    query = ([[
      [(line_comment) (block_comment)] @doc

      (import_list (import_declaration (import_spec (import_path) @path)) @import)
      (import_declaration (import_spec (import_path) @path)) @import

      %s
      %s

      (struct_declaration
        (visibility_modifiers)? @context ["struct" "union"] @context name: (_) @name
        generic_parameters: (_)? @context) @definition.type
      (struct_declaration [ %s ] @definition.field)
      (interface_declaration
        (visibility_modifiers)? @context "interface" @context name: (_) @name
        generic_parameters: (_)? @context) @definition.type
      (interface_declaration [
        (interface_method_definition name: (_) @name generic_parameters: (_)? @context signature: (_) @context)
        %s
      ] @definition.field)
      (enum_declaration (visibility_modifiers)? @context "enum" @context name: (_) @name) @definition.type
      (enum_declaration (enum_field_definition name: (_) @name) @definition.variant)
      (type_declaration
        (visibility_modifiers)? @context "type" @context name: (_) @name generic_parameters: (_)? @context
        "=" @context type: (_) @context) @definition.type

      (function_declaration (visibility_modifiers)? @context receiver: (_) @context %s) @definition.method
      (static_method_declaration
        (visibility_modifiers)? @context static_receiver: (_) @context "." @context %s) @definition.method
      (function_declaration (visibility_modifiers)? @context %s) @definition.function
    ]]):format(
      specs(
        "const_declaration",
        '(visibility_modifiers)? @context "const" @context',
        "const_definition",
        "definition.constant"
      ),
      specs(
        "global_var_declaration",
        '"__global"',
        "global_var_definition",
        'definition.constant (#set! prefix "global ")'
      ),
      FIELD,
      FIELD,
      SIGNATURE,
      SIGNATURE,
      SIGNATURE
    ),
  }
end
