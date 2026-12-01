-- YAML is data, not code: the skeleton is the top-level mapping keys with one
-- level of nested keys under them. A sequence of mappings is unwrapped, also
-- one that sits directly in another sequence, so a list of objects still
-- contributes its keys.
return function(U)
  local KEY = "key: (_) @name"
  local BLOCK = ("(block_node (block_mapping (block_mapping_pair %s) @definition.method))"):format(KEY)
  local FLOW = ("(flow_node (flow_mapping (flow_pair %s) @definition.method))"):format(KEY)
  local BLOCK_ITEM = "(block_node (block_sequence (block_sequence_item %s)))"
  local FLOW_VALUES = { FLOW, ("(flow_node (flow_sequence %s))"):format(FLOW) }
  local BLOCK_VALUES = {
    BLOCK,
    BLOCK_ITEM:format(BLOCK),
    BLOCK_ITEM:format(BLOCK_ITEM:format(BLOCK)),
    BLOCK_ITEM:format(FLOW),
    table.unpack(FLOW_VALUES),
  }

  local patterns = {}
  for _, pair in ipairs({ { "block_mapping_pair", BLOCK_VALUES }, { "flow_pair", FLOW_VALUES } }) do
    patterns[#patterns + 1] = ("(%s %s) @definition.key"):format(pair[1], KEY)
    for _, value in ipairs(pair[2]) do
      patterns[#patterns + 1] = ("(%s value: %s)"):format(pair[1], value)
    end
  end

  return {
    import_separator = ".",
    transparent = {
      document = true,
      block_node = true,
      block_mapping = true,
      block_sequence = true,
      block_sequence_item = true,
      flow_node = true,
      flow_mapping = true,
      flow_sequence = true,
    },

    render = {
      name = function(node, source)
        local key = U.compact_ws(U.get_text(node, source)):gsub("^%s+", ""):gsub("%s+$", "")
        return (key:gsub('^"(.-)"$', "%1"):gsub("^'(.-)'$", "%1"))
      end,
    },

    query = table.concat(patterns, "\n"),
  }
end
