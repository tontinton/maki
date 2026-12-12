return function(U)
  local get_text = U.get_text
  local find_child = U.find_child

  local ON = "ON "

  -- A statement can name more objects than the one it creates, which is the
  -- one right behind its keyword.
  local NAMED =
    [[((%s [(keyword_%s) (keyword_exists)] . (object_reference) @name) @definition.%s (#set! prefix "%s "))]]
  local COLUMNS = "(%s (column_definitions (column_definition name: (_) @name type: (_)? @context) @definition.field))"
  local BODY = '(%s (%s) @context.short @definition.field (#set! short "80"))'

  return {
    import_separator = ".",
    -- A file's statements are wrapped one by one, and those between BEGIN and
    -- END or COMMIT once more.
    scopes = { statement = true, block = true, transaction = true },

    summaries = {
      -- The columns of an index stand right behind its table, whatever the
      -- source has in between.
      ["context.on"] = function(node, source)
        local fields = find_child(node:parent(), "index_fields")
        return ON .. get_text(node, source) .. (fields and get_text(fields, source) or "")
      end,
    },

    -- Only what a statement defines is listed, and tree-sitter-sequel as
    -- published on crates.io cannot parse CREATE PROCEDURE at all.
    query = table.concat({
      "[(comment) (marginalia)] @doc",
      NAMED:format("create_table", "table", "class", "TABLE"),
      COLUMNS:format("create_table"),
      NAMED:format("create_view", "view", "type", "VIEW"),
      BODY:format("create_view", "create_query"),
      NAMED:format("create_materialized_view", "view", "type", "MATERIALIZED VIEW"),
      BODY:format("create_materialized_view", "create_query"),
      NAMED:format("create_type", "type", "type", "TYPE"),
      COLUMNS:format("create_type"),
      BODY:format("create_function", "function_body"),
      [[
        (create_type (enum_elements (literal) @name @definition.variant) (#set! kept "true"))
        (create_schema [(keyword_schema) (keyword_exists)] . (identifier) @name) @definition.module

        ((create_function
          (keyword_function) . (object_reference) @name (function_arguments)? @context
          (function_language)? @context
        ) @definition.routine (#set! prefix "FUNCTION "))

        ((create_trigger
          (keyword_trigger) . (object_reference) @name (keyword_on) . (object_reference) @context.on
        ) @definition.function (#set! prefix "TRIGGER "))
        ((create_trigger (keyword_trigger) . (object_reference) @name) @definition.function (#set! prefix "TRIGGER "))

        ; The grammar yields only the first identifier of a dotted index name,
        ; so a name that ON does not follow at once is left out.
        ((create_index
          column: (identifier) @name . (keyword_on) (object_reference) @context.on
        ) @definition.function (#set! prefix "INDEX "))
        ((create_index (object_reference) @context.on) @definition.function (#set! prefix "INDEX "))
      ]],
    }, "\n"),
  }
end
