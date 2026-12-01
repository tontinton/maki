return function(U)
  local get_text = U.get_text

  local SIGNATURE = [[
    name: (_) @name type_parameters: (_)? @context parameters: (_) @context
    "->"? @context return_type: (_)? @context
  ]]
  local FUNCTION = ("(function_definition %s)"):format(SIGNATURE)
  local DECORATED = ("(decorated_definition (decorator)+ @context definition: %s)"):format(FUNCTION)

  -- A class is listed with or without decorators in front of it.
  local function method(pattern)
    local body = ("(class_definition body: (block %s @definition.method))"):format(pattern)
    return ("%s\n(decorated_definition definition: %s)"):format(body, body)
  end

  local function dotted(text)
    local path = {}
    for part in text:gmatch("[^%.]+") do
      path[#path + 1] = part
    end
    return path
  end

  return {
    import_separator = ".",

    is_module_doc = function(node, source)
      if node:type() ~= "expression_statement" then
        return false
      end
      local first = node:child(0)
      if not first then
        return false
      end
      return first:type() == "string" and get_text(first, source):sub(1, 3) == '"""'
    end,

    import_paths = function(text)
      local cleaned = (text:match("^import (.+)") or text:match("^from (.+)") or text):match("^%s*(.-)%s*$")
      local base, names = cleaned:match("^(.+) import (.+)$")
      if not base then
        return { dotted(cleaned) }
      end
      local paths = {}
      for name in names:gmatch("[^,]+") do
        local path = dotted(base)
        path[#path + 1] = name:match("^%s*(.-)%s*$")
        paths[#paths + 1] = path
      end
      return paths
    end,

    query = table.concat({
      "[(import_statement) (import_from_statement)] @import @path",
      "(class_definition name: (_) @name) @definition.class",
      "(decorated_definition definition: (class_definition name: (_) @name)) @definition.class",
      FUNCTION .. " @definition.function",
      ("(decorated_definition definition: %s) @definition.function"):format(FUNCTION),
      method(FUNCTION),
      method(DECORATED),
      [[(expression_statement (assignment
        left: (identifier) @name "="? @context right: (_)? @context.short) @definition.constant
        (#match? @name "^[A-Z_]+$"))]],
    }, "\n"),
  }
end
