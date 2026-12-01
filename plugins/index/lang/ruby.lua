return function(_U)
  local METHODS = [==[[
    (method name: (_) @name parameters: (_)? @context)
    (singleton_method object: (_) @context "." @context name: (_) @name parameters: (_)? @context)
  ]]==]

  return {
    import_separator = "/",
    transparent = { module = true, body_statement = true },

    doc_comments = { comment = {} },

    query = table.concat({
      [[((call method: (identifier) @method arguments: (argument_list (string (string_content) @path))) @import
        (#match? @method "^require(_relative)?$"))]],
      "(module name: (_) @name) @definition.module",
      "(class name: (_) @name superclass: (_)? @context) @definition.class",
      ("(class body: (body_statement %s @definition.method))"):format(METHODS),
      METHODS .. " @definition.function",
      [[((assignment left: (_) @name "=" @context right: (_) @context.short) @definition.constant
        (#match? @name "^[A-Z]"))]],
    }, "\n"),
  }
end
