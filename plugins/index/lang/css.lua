-- CSS has no functions or types: the shape of a stylesheet is its selectors
-- and at-rules. Declarations are the body of the rule that owns them and are
-- never indexed on their own.
return function(U)
  local LABEL_TRUNCATE = 80
  -- A rule set is labeled with its selectors, an at-rule with its prelude
  -- (`@media screen and (min-width: 0)`).
  local NESTING = { "at_rule", "media_statement", "scope_statement", "supports_statement", "rule_set" }
  local RULES = {
    "(rule_set (selectors) @context.label)",
    "[(at_rule) (media_statement) (scope_statement) (supports_statement) (keyframes_statement)] @context.label",
  }

  local patterns = { "(import_statement) @import @path" }
  for _, rule in ipairs(RULES) do
    patterns[#patterns + 1] = rule .. " @definition.rule"
    -- Rules nested one level deep (inside `@media`, or CSS nesting) are worth a
    -- line of their own; anything deeper is detail.
    for _, parent in ipairs(NESTING) do
      patterns[#patterns + 1] = ("(%s (block %s @definition.method))"):format(parent, rule)
    end
  end

  return {
    import_separator = "/",

    render = {
      -- A prelude cannot contain `{`, so the first brace is where the block
      -- starts and everything before it is the label.
      ["context.label"] = function(node, source)
        local text = U.compact_ws(U.get_text(node, source):match("^[^{]*"))
        return U.truncate((text:gsub("^%s+", ""):gsub("%s+$", "")), LABEL_TRUNCATE)
      end,
    },

    import_prefixes = { "@import%s+" },

    query = table.concat(patterns, "\n"),
  }
end
