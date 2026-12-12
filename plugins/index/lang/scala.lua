return function(U)
  local expand_import = U.expand_import

  local MODIFIERS = [[
    (modifiers [
      "abstract" "final" "sealed" "implicit" "lazy" "override" (access_modifier) (inline_modifier) (infix_modifier)
      (open_modifier) (transparent_modifier)
    ]? @context)?
  ]]
  local SIGNATURE = [[
    MODIFIERS "def" @context name: (_) @name parameters: (_)* @context ":"? @context return_type: (_)? @context
  ]]
  local FUNCTIONS = ("(function_definition %s) @CAPTURE (function_declaration %s) @CAPTURE"):format(
    SIGNATURE,
    SIGNATURE
  )
  local VALUES = [[
    ((val_definition MODIFIERS "val" @context pattern: (_) @context.short ":"? @context type: (_)? @context.short) @CAPTURE)
    ((var_definition MODIFIERS "var" @context pattern: (_) @context.short ":"? @context type: (_)? @context.short) @CAPTURE)
    ((val_declaration
      MODIFIERS "val" @context [name: (_) ","] @name ":" @context type: (_) @context.short) @CAPTURE)
    ((var_declaration
      MODIFIERS "var" @context [name: (_) ","] @name ":" @context type: (_) @context.short) @CAPTURE)
  ]]
  local HEAD = [[
    name: (_) @name type_parameters: (_)? @context class_parameters: (_)* @context extend: (_)? @context
  ]]
  local MEMBERS = ("(%%s body: (template_body [ %s %s ]))"):format(
    (FUNCTIONS:gsub("CAPTURE", "definition.method")),
    (VALUES:gsub("@CAPTURE", '@definition.field (#set! ranged "true")'))
  )

  return {
    import_separator = ".",

    import_paths = function(text)
      return expand_import(text:match("^import%s+(.-)[;%s]*$") or text, ".")
    end,

    query = ([[
      ((block_comment) @doc (#match? @doc "^/\\*\\*"))

      (import_declaration) @import @path
      (package_clause name: (_) @name) @definition.module

      (class_definition MODIFIERS "case"? @context "class" @context HEAD) @definition.class
      (object_definition
        MODIFIERS "case"? @context "object" @context name: (_) @name extend: (_)? @context) @definition.class
      (trait_definition MODIFIERS "trait" @context HEAD) @definition.trait
      %s %s %s

      (enum_definition MODIFIERS "enum" @context HEAD) @definition.type
      (enum_definition body: (enum_body (enum_case_definitions
        [(simple_enum_case name: (_) @name) (full_enum_case name: (_) @name)] @definition.variant))
        (#set! kept "true"))
      (type_definition
        MODIFIERS (opaque_modifier)? @context "type" @context name: (_) @name
        type_parameters: (_)? @context "="? @context type: (_)? @context) @definition.type

      %s %s
    ]])
      :format(
        MEMBERS:format("class_definition"),
        MEMBERS:format("object_definition"),
        MEMBERS:format("trait_definition"),
        (FUNCTIONS:gsub("CAPTURE", "definition.function")),
        (VALUES:gsub("CAPTURE", "definition.constant"))
      )
      :gsub("HEAD", HEAD)
      :gsub("MODIFIERS", MODIFIERS),
  }
end
