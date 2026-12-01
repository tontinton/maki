return function(U)
  local get_text = U.get_text

  local DOC_ATTRS = { doc = true, moduledoc = true, typedoc = true, spec = true }
  local IMPORT = "(call target: (identifier) @keyword (arguments . (_) @path)) @import"
  local IS_IMPORT = '(#match? @keyword "^(alias|import|require|use)$")'
  local FUNCTION =
    "(call target: (identifier) @context (arguments . [(call) (identifier) (binary_operator)] @name)) @definition.%s"
  local IS_FUNCTION = '(#match? @context "^defp?$")'
  local IN_MODULE = '((call target: (identifier) @module (do_block %s)) (#eq? @module "defmodule") %s)'

  local function call_target(node, source)
    if node:type() ~= "call" then
      return nil
    end
    local t = node:field("target")[1]
    return t and get_text(t, source) or nil
  end

  local function attr_name(node, source)
    if node:type() ~= "unary_operator" then
      return nil
    end
    local op = node:field("operator")[1]
    if not op or get_text(op, source) ~= "@" then
      return nil
    end
    local operand = node:field("operand")[1]
    if not operand then
      return nil
    end
    local ok = operand:type()
    if ok == "identifier" or ok == "alias" then
      return get_text(operand, source)
    elseif ok == "call" then
      return call_target(operand, source)
    end
    return nil
  end

  return {
    import_separator = ".",

    is_doc_comment = function(node, source)
      local ck = node:type()
      if ck == "comment" then
        return true
      end
      if ck == "unary_operator" then
        local name = attr_name(node, source)
        return name ~= nil and DOC_ATTRS[name] == true
      end
      return false
    end,

    query = table.concat({
      ("(%s %s)"):format(IMPORT, IS_IMPORT),
      IN_MODULE:format(IMPORT, IS_IMPORT),
      [[((call target: (identifier) @context (arguments . (_) @name)) @definition.class
        (#eq? @context "defmodule"))]],
      IN_MODULE:format(FUNCTION:format("method"), IS_FUNCTION),
      ("(%s %s)"):format(FUNCTION:format("function"), IS_FUNCTION),
      [[((unary_operator
        operator: "@" @context operand: [(identifier) @name (alias) @name (call target: (_) @name)]
      ) @definition.constant (#match? @name "^[A-Z]"))]],
    }, "\n"),
  }
end
