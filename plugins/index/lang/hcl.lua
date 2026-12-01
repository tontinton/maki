-- HCL files are nested blocks of attributes rather than code, so the skeleton
-- is the top-level blocks with their direct members as children. Attributes
-- outside any block (a .tfvars file) render as `name = value` constants.
return function(U)
  local LABEL_TRUNCATE = 80
  -- A block's only identifier / string_lit children are its type and labels,
  -- which together read as `resource "aws_instance" "web"`.
  local BLOCK = "(block [(identifier) (string_lit)]* @context)"

  return {
    import_separator = "",
    transparent = { body = true },

    render = {
      ["context.attribute"] = function(node, source)
        return U.truncate(U.compact_ws(U.get_text(node, source)), LABEL_TRUNCATE)
      end,
    },

    -- Members are listed by name only: a top-level block is a section header,
    -- and its values are detail the reader can open the file for.
    query = ([[
      %s @definition.block
      (block (body %s @definition.method))
      (block (body (attribute (identifier) @name) @definition.method))
      (attribute) @context.attribute @definition.constant
    ]]):format(BLOCK, BLOCK),
  }
end
