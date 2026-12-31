local ToolView = require("@maki/tool_view")
local output_limits = require("@maki/output_limits")
local partial = require("@maki/partial")
local bash_log = require("bash_log")

local RTK_REWRITE_TIMEOUT_MS = 2000
local RTK_UNSUPPORTED_FLAGS = {
  " -o ",
  " -not ",
  " ! ",
  " -exec ",
  " -execdir ",
  " -print0",
  " -delete",
  " -ok ",
  " -okdir ",
  " -fprint",
  " -fls ",
  " -fprintf ",
}
-- Lines up to this size reach bash whole, so the log keeps long JSON or
-- minified code intact. A line that never ends still stays out of the
-- shared heap.
local LOG_LINE_BYTES = 1024 * 1024
local LOG_EXT = ".log"
local NO_SESSION_ERR = "no chat session to keep the output log under"
local FINISHED_ERR = "the command already finished"
local RECEIPT_TAIL_LINES = 20
local FALLBACK_TAIL_LINES = 2000
local FALLBACK_TAIL_BYTES = 50 * 1024
local LOG_MAX_BYTES = 32 * 1024 * 1024
local LOG_MAX_BYTES_CEILING = 1024 * 1024 * 1024
local FOREGROUND_NOTE = "[Could not start in the background (%s). Ran in the foreground.]"
local EARLIER_IN_LOG = "[%d earlier lines are in the full output log]"
local EARLIER_ROTATED = "[%d earlier lines are in the full output log or %s; the oldest may be gone]"
local EARLIER_DROPPED = "[%d earlier lines dropped]"
local FULL_OUTPUT_PATTERN = "^(.*)\nFull output: ([^\n]+)$"
local FULL_OUTPUT_LINE = "Full output: %s"
local EXPIRE_BACKGROUND = { expire = "background" }
local EXIT_ANNOTATION = "exit %d"
-- A shell command a file tool does the same job as: only with these flags,
-- never past `reject`, and only with `require` when it has one. Anything
-- else stays in bash without a note, since the tool could not do it.
local FILE_TOOLS = {
  cat = { tool = "read", flags = { ["-n"] = true } },
  head = { tool = "read", flags = { ["-n"] = true } },
  tail = { tool = "read", flags = { ["-n"] = true } },
  sed = { tool = "read", flags = { ["-n"] = true }, require = "%s%-n%s+['\"]?%d+,?%d*p['\"]?%s" },
  grep = {
    tool = "grep",
    flags = {
      ["-n"] = true,
      ["-i"] = true,
      ["-r"] = true,
      ["-R"] = true,
      ["-E"] = true,
      ["-H"] = true,
      ["-e"] = true,
      ["-A"] = true,
      ["-B"] = true,
      ["-C"] = true,
      ["-c"] = true,
      ["-l"] = true,
      ["--include"] = true,
    },
  },
  rg = {
    tool = "grep",
    flags = {
      ["-n"] = true,
      ["-i"] = true,
      ["-e"] = true,
      ["-A"] = true,
      ["-B"] = true,
      ["-C"] = true,
      ["-c"] = true,
      ["-l"] = true,
      ["-g"] = true,
      ["--glob"] = true,
      ["-t"] = true,
      ["--type"] = true,
    },
  },
  find = {
    tool = "glob",
    flags = { ["-name"] = true, ["-iname"] = true, ["-path"] = true, ["-type"] = true },
    reject = "%-type%s+[^f%s]",
  },
  ls = { tool = "list", flags = { ["-a"] = true, ["-A"] = true, ["-1"] = true } },
}
-- `rg x | head -20` is a search with a limit, which these tools take
-- themselves.
local TOOLS_WITH_LIMIT = { read = true, grep = true }
-- What holds a few reads together without doing work of its own:
-- `V=dir; cd "$V"; cat a; echo ---; cat b 2>/dev/null` is still two reads.
local GLUE_COMMANDS = { echo = true, cd = true }
local GLUE_TYPES = {
  comment = true,
  variable_assignment = true,
  file_redirect = true,
}
local HEAD_SINK_PATTERNS = { "^head$", "^head%s+%-n%s*%d+$", "^head%s+%-%d+$" }
local FLAG_PATTERN = "%s(%-%-?%w[%w%-]*)"
local SHORT_FLAGS_PATTERN = "^%-(%w+)$"
local WRITES_FILE_PATTERN = ">>?%s*[^&%s]"
local DEV_NULL = "/dev/null"
local FILE_TOOL_NOTE_HEAD = "[Use dedicated tools for files, not bash: "
local FILE_TOOL_NOTE = FILE_TOOL_NOTE_HEAD .. "%s. The command still ran.]"
local FILE_TOOL_ITEM = "the %s tool instead of %s"

local rtk_available
local fallback_log_seq = 0

-- A leading `cd` names a workdir only when the argument is a plain word.
-- Redirects (`cd x 2>/dev/null && y` used to yield a cwd of `x 2>/dev/null`),
-- globs, quotes or substitution say more than "a path", so the hint steps
-- aside and bash runs the raw command. A quoted path loses the hint, which
-- costs only the title's directory. The command itself still runs correctly.
local CD_PLAIN_DIR = "^cd%s+([^<>&|;$`()*?%[%]{}\\%s\"']+)%s+&&%s+(.+)$"

-- A Windows drive path is the one argument whose unquoted backslashes are
-- literal: the prompt shows the cwd as `C:\...` and models copy it verbatim,
-- while git-bash eats the backslashes and cmd.exe's `cd` does not cross
-- drives, so this form must stay a hint instead of reaching a shell.
local CD_DRIVE_DIR = "^cd%s+([%a]:\\[^<>&|;$`()*?%[%]{}%s\"']*)%s+&&%s+(.+)$"

local function parse_cd_hint(input)
  if input.workdir then
    return input.command, input.workdir
  end
  local dir, tail = input.command:match(CD_PLAIN_DIR)
  if not dir then
    dir, tail = input.command:match(CD_DRIVE_DIR)
  end
  if dir then
    return tail, dir
  end
  return input.command, nil
end

local function normalize_sep(s)
  return s:gsub("\\", "/")
end

local function relative_path(p)
  local np = normalize_sep(p)
  local cwd = maki.uv.cwd()
  if cwd then
    cwd = normalize_sep(cwd)
    if np:sub(1, #cwd + 1) == cwd .. "/" then
      local rel = np:sub(#cwd + 2)
      return rel == "" and "." or rel
    end
    if np == cwd then
      return "."
    end
  end
  local home = maki.uv.os_homedir()
  if home then
    home = normalize_sep(home)
    if np:sub(1, #home + 1) == home .. "/" then
      local rel = np:sub(#home + 2)
      return rel == "" and "~" or "~/" .. rel
    end
  end
  return p
end

local function rtk_find_unsupported(cmd)
  if not cmd:match("^rtk find ") then
    return false
  end
  for _, flag in ipairs(RTK_UNSUPPORTED_FLAGS) do
    if cmd:find(flag, 1, true) then
      return true
    end
  end
  return false
end

local function run_rtk(cmd)
  local id = maki.fn.jobstart(cmd)
  if not id then
    return nil
  end
  local result = maki.fn.jobwait(id, RTK_REWRITE_TIMEOUT_MS)
  if not result then
    maki.fn.jobstop(id)
  end
  return result
end

local function rtk_rewrite(command, ctx)
  if ctx:output_mode() == "full" then
    return nil
  end
  local config = ctx:config()
  if config and not config.rtk then
    return nil
  end

  if rtk_available == nil then
    local result = run_rtk({ "rtk", "--version" })
    rtk_available = result ~= nil and result.exit_code == 0
  end

  if not rtk_available then
    return nil
  end

  local cmd = command:match("^%s*(.-)%s*$")
  if cmd:match("^cargo ") and cmd:find(" -- ", 1, true) then
    return nil
  end

  local result = run_rtk({ "rtk", "rewrite", command })
  if not result then
    return nil
  end

  if result.exit_code ~= 0 and result.exit_code ~= 3 then
    return nil
  end

  local rewritten = (result.stdout or ""):match("^%s*(.-)%s*$")
  if rewritten == "" or rewritten == command:match("^%s*(.-)%s*$") then
    return nil
  end
  if rtk_find_unsupported(rewritten) then
    return nil
  end
  return rewritten
end

local function log_path(ctx, session)
  local call_id = ctx:tool_use_id()
  -- A call nested in a batch has no id of its own.
  if not call_id then
    fallback_log_seq = fallback_log_seq + 1
    call_id = ("bash-%d-%d"):format(os.time(), fallback_log_seq)
  end
  local dir, dir_err = maki.session.data_dir({ session = session })
  if not dir then
    return nil, dir_err
  end
  return maki.fs.joinpath(dir, call_id:gsub("[^%w_%-]", "_") .. LOG_EXT)
end

-- Says where the lines the tail pushed out can still be found.
local function earlier_note(log, dropped)
  if not log or log.broken or log.truncated then
    return EARLIER_DROPPED:format(dropped)
  end
  if log.rotated_path then
    return EARLIER_ROTATED:format(dropped, log.rotated_path)
  end
  return EARLIER_IN_LOG:format(dropped)
end

local function receipt(tail, path, max_bytes)
  local text, count = bash_log.tail_text(tail, RECEIPT_TAIL_LINES)
  local progress = FULL_OUTPUT_LINE:format(path)
  if count == 0 then
    return "Running in the background. No output yet.\n" .. progress
  end
  local heading = count == 1 and "Last line:" or ("Last %d lines:"):format(count)
  local shown = output_limits.cut_middle(text, RECEIPT_TAIL_LINES, max_bytes)
  return ("Running in the background. %s\n%s\n%s"):format(heading, shown, progress)
end

-- The body already shows the highlighted command, so the title only carries
-- what the model says it does. Once a model pastes the command into
-- `description`, it copies its own past calls and keeps doing it, so a
-- description that is blank or just the command counts as none.
local function description_of(input)
  local description = input.description
  if not description or not description:find("%S") then
    return nil
  end
  if description == input.command or description == parse_cd_hint(input) then
    return nil
  end
  return description
end

local function create_bash_view(command, ctx)
  local tol = ctx:tool_output_lines()
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, {
    max_lines = (tol and tol.bash) or 3,
    keep = "tail",
    max_line_bytes = output_limits.DEFAULT_MAX_LINE_BYTES,
  })
  view:set_header(maki.split(command, "\n"))
  maki.async.run(function()
    local highlighted = maki.ui.highlight(command, "bash")
    if highlighted then
      view:set_header(highlighted)
    end
  end)
  buf:on("click", function()
    view:toggle()
  end)
  return buf, view
end

local COMPLEX_TYPES = {
  command_substitution = true,
  process_substitution = true,
  subshell = true,
  arithmetic_expansion = true,
}

-- The tree and bash do not always agree: some substitutions stay plain text in
-- the tree, and some tokens swallow the command that follows them. So we also
-- read the source text and only trust the few places bash never expands. A
-- false hit is one more prompt.
local SUBSTITUTION_MARKERS = { "$(", "`", "<(", ">(" }

-- In double quotes and heredoc bodies bash leaves `<(` and `>(` alone, and code
-- like `Vec<(A, B)>` or `x=>(x)` is full of them.
local QUOTED_MARKERS = { "$(", "`" }
local QUOTED_TYPES = { string = true, string_content = true, heredoc_body = true, heredoc_content = true }

-- Bash glues the next line onto a `$` and ends the command at a CRLF. The tree
-- does neither.
local MISREAD_LINE_BREAKS = { "$\\\n", "\\\r\n" }

-- Bash ends these at a line break. The tree goes on when the next line starts
-- with a backslash, or right after a lone `$`.
local ONE_LINE_TYPES = {
  command = true,
  declaration_command = true,
  unset_command = true,
  redirected_statement = true,
  file_redirect = true,
  simple_expansion = true,
}

-- Here the next line is only text. The tree reads the start of a heredoc body as
-- more words of the `> file` before it.
local TEXT_PARENTS = { heredoc_redirect = true, string = true }

-- Not all of their text has a child node.
local PARTIAL_TEXT_TYPES = { string = true, heredoc_body = true, expansion = true }

local PATTERN_TYPES = { regex = true, extglob_pattern = true }
local QUOTE_PATTERN = "['\"]"

-- Bash can end `${...}` at an earlier `}` than the tree and reads `'` inside
-- `"${...}"` as plain text, so no quotes and nothing that starts a command.
local PLAIN_EXPANSION_PATTERN = "^[^;&|<>()`'\n]*}$"

-- `E`, `'E'`, `"E"` or `\E`, then the rest of the heredoc.
local HEREDOC_PATTERN = "^%d*<<(%-?)[ \t]*(['\"\\]?)([%w_]+)(['\"]?)([ \t\n].*)$"

-- What runs next to the heredoc, and may bring a second one.
local HEREDOC_CHAIN_TYPES = { pipeline = true, ["&&"] = true, ["||"] = true }

local function contains_any(text, needles)
  for _, needle in ipairs(needles) do
    if text:find(needle, 1, true) then
      return true
    end
  end
  return false
end

-- Left to right in pairs, so the backtick in `\\` + backtick stays live.
local function strip_escapes(text)
  return (text:gsub("\\(.)", function(char)
    return char == "\n" and "" or " "
  end))
end

-- `#` starts a comment only after a real blank, not in `\ #` or a joined line.
local function is_comment_misread(node, source)
  local _, _, start_byte = node:start()
  return not ("\n\n" .. source:sub(start_byte - 1, start_byte)):find("[^\\][ \t\n]$")
end

-- Bash ends a heredoc at the first line that is only the delimiter. The tree
-- also takes a line that starts with it, and reads `E>f` as one delimiter. When
-- the body starts with a backslash, the tree has it as shell words, where a
-- quote or a `#` would hide a substitution.
local function is_heredoc_misread(node, source)
  for child in node:iter_children() do
    if HEREDOC_CHAIN_TYPES[child:type()] then
      return true
    end
  end
  local _, _, start_byte = node:start()
  local _, _, end_byte = node:end_()
  local text = (source .. "\n"):sub(start_byte + 1, end_byte + 1)
  local dash, open, delimiter, close, body = text:match(HEREDOC_PATTERN)
  if not delimiter or close ~= (open == "\\" and "" or open) then
    return true
  end
  if open == "" then
    -- This also holds the rest of the `<<E` line. Bash does run `<(` there, but
    -- the tree shows it, so `is_complex` finds it.
    body = strip_escapes(body)
    if contains_any(body, QUOTED_MARKERS) then
      return true
    end
  end
  local indent = dash == "-" and "\t*" or ""
  local _, stop = body:find("\n" .. indent .. delimiter .. "\n")
  return stop ~= #body
end

-- `<<'E'`, `<<"E"` and `<<\E` turn off expansion, so the body is only text.
local function is_quoted_heredoc_body(node, source)
  if node:type() ~= "heredoc_body" then
    return false
  end
  local redirect = node:parent()
  if not redirect then
    return false
  end
  for child in redirect:iter_children() do
    if child:type() == "heredoc_start" then
      return maki.treesitter.get_node_text(child, source):find("['\"\\]") ~= nil
    end
  end
  return false
end

local function is_text_misread(node, kind, source)
  local text = maki.treesitter.get_node_text(node, source)
  if kind == "ansi_c_string" then
    return text:find("'", 3, true) ~= #text
  end
  text = strip_escapes(text)
  if kind == "expansion" then
    return not text:find(PLAIN_EXPANSION_PATTERN)
  end
  if PATTERN_TYPES[kind] and (node:parent():type() == "command" or text:find(QUOTE_PATTERN)) then
    return true
  end
  return contains_any(text, QUOTED_TYPES[kind] and QUOTED_MARKERS or SUBSTITUTION_MARKERS)
end

-- The commands that the tree hides as arguments of the line above them.
local function swallowed_lines(node, source)
  local lines = {}
  if not ONE_LINE_TYPES[node:type()] or TEXT_PARENTS[node:parent():type()] then
    return lines
  end
  local _, _, node_end = node:end_()
  local previous_end
  for child in node:iter_children() do
    if previous_end then
      local _, _, start_byte = child:start()
      -- The line break can be part of the word itself.
      local text_start = source:match("^%s*()", start_byte + 1)
      if strip_escapes(source:sub(previous_end + 1, text_start - 1)):find("\n", 1, true) then
        lines[#lines + 1] = source:sub(text_start, node_end)
      end
    end
    _, _, previous_end = child:end_()
  end
  return lines
end

local function is_complex(node, source)
  local kind = node:type()
  if COMPLEX_TYPES[kind] or #swallowed_lines(node, source) > 0 then
    return true
  end
  if kind == "raw_string" or is_quoted_heredoc_body(node, source) then
    return false
  end
  if kind == "comment" then
    return is_comment_misread(node, source)
  end
  if kind == "heredoc_redirect" and is_heredoc_misread(node, source) then
    return true
  end
  if (node:child_count() == 0 or PARTIAL_TEXT_TYPES[kind]) and is_text_misread(node, kind, source) then
    return true
  end
  for child in node:iter_children() do
    if is_complex(child, source) then
      return true
    end
  end
  return false
end

local REDIRECT_TYPES = {
  file_redirect = true,
  heredoc_redirect = true,
  herestring_redirect = true,
}

-- Nodes we walk through instead of turning into a scope. `redirected_statement`
-- has to be one of them: tree-sitter hangs a trailing `2>&1` off the entire
-- `cd x && cargo test` chain rather than off `cargo test`, so treating it as a
-- leaf turns the whole chain into a single scope starting with `cd `, and a
-- `cd *` allow rule then quietly covers whatever runs after the `&&`.
local WALK_THROUGH_TYPES = {
  program = true,
  list = true,
  pipeline = true,
  redirected_statement = true,
}

-- What counts as a command inside a block or a substitution. The words and
-- quotes around it do not.
local COMMAND_TYPES = {
  command = true,
  declaration_command = true,
  test_command = true,
  unset_command = true,
}

local function node_text(node, source)
  return maki.treesitter.get_node_text(node, source):match("^%s*(.-)%s*$")
end

local STDIN_REDIRECT_TYPES = {
  heredoc_redirect = true,
  herestring_redirect = true,
}

-- A command fed by a here-document filters text, and one whose output lands
-- in a file writes it, so neither is a read a file tool could do.
local function redirect_rules_out_file_tool(node, source)
  for child in node:iter_children() do
    local kind = child:type()
    if STDIN_REDIRECT_TYPES[kind] then
      return true
    end
    if kind == "file_redirect" then
      local text = node_text(child, source)
      if text:find(WRITES_FILE_PATTERN) and not text:find(DEV_NULL, 1, true) then
        return true
      end
    end
  end
  return false
end

-- `-rn` and `-20` are short flags and a line count written together.
local function flag_allowed(flags, flag)
  if flags[flag] then
    return true
  end
  local short = flag:match(SHORT_FLAGS_PATTERN)
  if not short then
    return false
  end
  for char in short:gmatch(".") do
    if not char:match("%d") and not flags["-" .. char] then
      return false
    end
  end
  return true
end

local function file_tool_for(name, text)
  local spec = FILE_TOOLS[name]
  if not spec or (spec.reject and text:find(spec.reject)) or (spec.require and not text:find(spec.require)) then
    return nil
  end
  for flag in text:gmatch(FLAG_PATTERN) do
    if not flag_allowed(spec.flags, flag) then
      return nil
    end
  end
  return spec.tool
end

local function command_name(command, source)
  local name_node = command:field("name")[1]
  return name_node and node_text(name_node, source)
end

local function file_tool_use(command, source)
  local name = command_name(command, source)
  local tool = name and file_tool_for(name, node_text(command, source))
  return tool and { tool = tool, command = name }
end

local function head_limited_command(pipeline, source)
  local commands = {}
  for child in pipeline:iter_children() do
    if child:named() then
      commands[#commands + 1] = child
    end
  end
  if #commands ~= 2 or commands[1]:type() ~= "command" or commands[2]:type() ~= "command" then
    return nil
  end
  local sink = node_text(commands[2], source)
  for _, pattern in ipairs(HEAD_SINK_PATTERNS) do
    if sink:match(pattern) then
      return commands[1]
    end
  end
  return nil
end

-- Only a plain command that reads files counts. In a pipe the other side
-- does work no tool takes over (`cargo test | tail`, `cat f | jq .`), bar a
-- `head` that only cuts the output. Block forms and substitutions are
-- scripting. Returns false once the line holds such work: it needs bash
-- anyway, so a note on the reads that ride along is noise.
local function collect_file_tool_uses(node, source, uses)
  if redirect_rules_out_file_tool(node, source) then
    return false
  end
  local kind = node:type()
  if GLUE_TYPES[kind] then
    return true
  end
  if kind == "command" then
    local use = file_tool_use(node, source)
    uses[#uses + 1] = use
    return use ~= nil or GLUE_COMMANDS[command_name(node, source)] == true
  end
  if kind == "pipeline" then
    local limited = head_limited_command(node, source)
    local use = limited and file_tool_use(limited, source)
    if not (use and TOOLS_WITH_LIMIT[use.tool]) then
      return false
    end
    uses[#uses + 1] = use
    return true
  end
  if not WALK_THROUGH_TYPES[kind] then
    return false
  end
  for child in node:iter_children() do
    if child:named() and not collect_file_tool_uses(child, source, uses) then
      return false
    end
  end
  return true
end

local function file_tool_note(command, ctx)
  local parser = maki.treesitter.get_parser(command, "bash")
  if not parser then
    return nil
  end
  local uses = {}
  if not collect_file_tool_uses(parser:parse()[1]:root(), command, uses) then
    return nil
  end
  local callable = {}
  for _, tool in ipairs(maki.agent.callable_tools(ctx) or {}) do
    callable[tool.name] = true
  end
  local items, seen = {}, {}
  for _, use in ipairs(uses) do
    local item = FILE_TOOL_ITEM:format(use.tool, use.command)
    if callable[use.tool] and not seen[item] then
      seen[item] = true
      items[#items + 1] = item
    end
  end
  return #items > 0 and FILE_TOOL_NOTE:format(table.concat(items, ", ")) or nil
end

local collect_commands

local function collect_nested(node, source, nested)
  for _, line in ipairs(swallowed_lines(node, source)) do
    nested[#nested + 1] = line
  end
  for child in node:iter_children() do
    local kind = child:type()
    if COMMAND_TYPES[kind] or WALK_THROUGH_TYPES[kind] then
      for _, cmd in ipairs(collect_commands(child, source, nested)) do
        nested[#nested + 1] = cmd
      end
    else
      collect_nested(child, source, nested)
    end
  end
end

-- Anything we don't walk through becomes one scope, its own text. That covers
-- plain commands and the block forms (`if`, `while`, subshells) we deliberately
-- keep whole, plus any node type we never thought of, which is what we want:
-- an unknown node has to end up in front of the user, not get dropped. The
-- commands inside such a scope go to `nested`, for the deny rules.
function collect_commands(node, source, nested)
  if not WALK_THROUGH_TYPES[node:type()] then
    collect_nested(node, source, nested)
    local text = node_text(node, source)
    -- `git () { rm x; }` starts like a `git` command, so a `git *` rule would
    -- allow it.
    if node:type() == "function_definition" and not text:find("^function%s") then
      text = "function " .. text
    end
    return text ~= "" and { text } or {}
  end

  local out, redirects = {}, {}
  for child in node:iter_children() do
    local kind = child:type()
    if child:named() and kind ~= "comment" then
      if REDIRECT_TYPES[kind] then
        collect_nested(child, source, nested)
        redirects[#redirects + 1] = node_text(child, source)
      else
        for _, cmd in ipairs(collect_commands(child, source, nested)) do
          out[#out + 1] = cmd
        end
      end
    end
  end

  -- The redirect belongs to the last command of the chain, the one bash would
  -- actually apply it to. A bodiless `> log` has no such command and still
  -- truncates the file, so it becomes a scope of its own instead of vanishing.
  if #redirects > 0 then
    local text = table.concat(redirects, " ")
    if #out > 0 then
      out[#out] = out[#out] .. " " .. text
    else
      out[1] = text
    end
  end
  return out
end

local description = [[Execute a bash command.
Commands run in the session's working directory (see Environment) by default.

- Read, list, search, edit, append, and create files with dedicated tools, not cat/ls/find/grep/sed/python/printf/echo or heredocs. Use write with append=true to append. Bash is for git, builds, tests, and file management (mv, cp, rm, mkdir).
- Use `workdir` param instead of `cd <dir> && <cmd>` patterns.
- Do NOT use to communicate text to the user.
- Chain dependent commands with `&&`. Use batch for independent ones.
- Provide a short `description` (3-5 words).
- Output sent to the model is cut beyond 2000 lines or 50KB; the reply then names a log with the full output.
- Interactive commands (sudo, ssh prompts) fail immediately.]]

maki.api.register_prompt_hint({
  slot = "tool_usage",
  content = [[- Read, list, search, edit, append, and create files with dedicated tools, even outside cwd. Bash is for git, builds, tests, and file management (mv, cp, rm, mkdir).
- Use write with append=true to append, edit or multiedit to modify, and write to create. Never use bash, Python, printf/echo redirection, or heredocs for these operations.
- Examples: append `server.port=8080` with write(path="app.properties", content="server.port=8080\n", append=true); replace `debug=false` with read then edit(path="app.properties", old_string="debug=false", new_string="debug=true"); create notes.txt with write(path="notes.txt", content="hello\n").]],
})

local opts = maki.api.register_options(output_limits.extend({
  timeout_secs = {
    default = 120,
    min = 5,
    desc = "Kill the command after this many seconds. A call's `timeout` param overrides it.",
  },
  background_on_timeout = {
    default = false,
    desc = "Move a command that hits its timeout to the background instead of killing it. Main agent only, and only while background tasks are on.",
  },
  file_tool_note = {
    default = false,
    desc = "When the model reads or searches files with a plain `cat`, `grep`, `ls` or similar, add a note that names the file tool to use. The command still runs.",
  },
  background_log_bytes = {
    default = LOG_MAX_BYTES,
    min = 1024,
    desc = "Size at which the [output log](/docs/background-tasks/#bash-logs) of a command rotates to `.log.1`, at most 1 GiB.",
  },
}))

maki.api.register_tool({
  name = "bash",
  kind = "execute",
  description = description,
  schema = {
    type = "object",
    properties = {
      { name = "command", type = "string", description = "The bash command to execute", required = true },
      {
        name = "description",
        type = "string",
        description = "What the command does in 3-5 words, not the command itself",
      },
      { name = "timeout", type = "integer", description = "Timeout in seconds (default 120)" },
      { name = "workdir", type = "string", description = "Working directory (default: cwd)" },
      {
        name = "background",
        type = "boolean",
        description = "Run the command in the background: returns at once, the result arrives as a message in a later turn. Without it, the call waits for the command and returns its output in this turn. Prefer for slow commands whose result your next step doesn't need.",
        needs_background = true,
      },
    },
  },
  permission = "run",
  start_annotation = { field = "timeout", kind = "timeout" },
  permission_scopes = function(input)
    local command: string? = input.command
    if not command or command:match("^%s*$") then
      return nil
    end

    local parser = maki.treesitter.get_parser(command, "bash")
    if not parser then
      return { scopes = { command }, force_prompt = true }
    end

    local root = parser:parse()[1]:root()
    local nested = {}
    local segments = collect_commands(root, command, nested)
    -- The tree may miss a command here, so only the user can allow the line, and
    -- we ask about all of it. But yolo skips that question, so the commands we did
    -- find go along for the deny rules.
    if root:has_error() or contains_any(command, MISREAD_LINE_BREAKS) or is_complex(root, command) then
      table.move(segments, 1, #segments, #nested + 1, nested)
      return { scopes = { command }, force_prompt = true, deny_scopes = nested }
    end
    if #segments == 0 then
      segments = { command }
    end
    -- A deny rule only looks at how a scope starts, so it needs the `rm` inside a
    -- loop on its own.
    return { scopes = segments, force_prompt = false, deny_scopes = nested }
  end,

  header = function(input)
    -- The body leaves out a leading `cd`, so the title keeps the directory.
    local _, workdir = parse_cd_hint(input)
    local dir = workdir and relative_path(workdir)
    local title = description_of(input) or ""
    if dir and dir ~= "." then
      title = title == "" and "in " .. dir or title .. " in " .. dir
    end
    return { header = title, compact = input.command }
  end,

  restore = function(input, output, is_error, ctx)
    local command = parse_cd_hint(input)
    local buf, view = create_bash_view(command, ctx)
    local file_note
    if output:sub(1, #FILE_TOOL_NOTE_HEAD) == FILE_TOOL_NOTE_HEAD then
      file_note, output = output:match("^([^\n]*)\n?(.*)$")
    end
    local timeout_secs = output:match("^tool bash timed out after (%d+)s$")
    local text, log_file = output:match(FULL_OUTPUT_PATTERN)
    text = text or output
    if timeout_secs then
      view:append({ { "Timed out after " .. timeout_secs .. "s", "dim" } })
    elseif is_error then
      local body, code = text:match("^(.-)\nExit code: (%d+)$")
      if body then
        view:append_text(body)
        view:append({ { "Exit code: " .. code, "dim" } })
      else
        view:append_text(text)
      end
    else
      if text == "Exit code: 0" or text == "" then
        view:clear()
        view:append({ { "No output", "dim" } })
      else
        view:append_text(text)
      end
    end
    if log_file then
      view:append({ { FULL_OUTPUT_LINE:format(tostring(log_file)), "dim" } })
    end
    if file_note then
      view:append({ { file_note, "dim" } })
    end
    view:finish()
    return buf
  end,

  handler = function(input, ctx)
    if not input.command then
      return { llm_output = "error: command is required", is_error = true }
    end

    local started_at = os.time()
    local command, workdir = parse_cd_hint(input)
    local timeout_secs = input.timeout or opts.timeout_secs
    local max_lines, max_bytes = output_limits.resolve(opts, ctx)

    ctx:set_deadline(timeout_secs, opts.background_on_timeout and EXPIRE_BACKGROUND or nil)

    -- Code that calls bash parses the reply, so a note would corrupt it.
    local file_note = opts.file_tool_note and ctx:output_mode() ~= "full" and file_tool_note(command, ctx) or nil
    local notes = { file_note }

    local rewritten = rtk_rewrite(command, ctx)
    if rewritten then
      command = rewritten
    end

    local buf, view = create_bash_view(command, ctx)

    -- The reply comes from `collected` until the call moves to the
    -- background, and from the bounded `tail` after. The log opens once the
    -- output outgrows the reply or the call moves, and gets every line.
    local collected = output_limits.collector(max_lines, max_bytes)
    local tail, log, log_err
    local log_gate = maki.async.semaphore(1)
    local has_output = false
    local finishing, finished = false, false

    -- The log opens right before the collector drops its first line, so it
    -- starts with everything printed so far. A failed open is remembered.
    -- Otherwise a call that cannot log would retry on every line, and a
    -- later move could start a log with a hole in it. The gate stops a move
    -- and an overflow from opening the log twice.
    local function open_log()
      local permit = log_gate:acquire()
      if not log and not log_err then
        local session = ctx:session_id()
        local path
        if session then
          path, log_err = log_path(ctx, session)
        else
          log_err = NO_SESSION_ERR
        end
        if path then
          local opened, open_err = bash_log.open(path, math.min(opts.background_log_bytes, LOG_MAX_BYTES_CEILING))
          if opened then
            log = opened
            local lines = collected:newest()
            if #lines > 0 then
              log:push(table.concat(lines, "\n") .. "\n")
            end
          else
            log_err = "cannot open the output log: " .. open_err
          end
        end
      end
      permit:release()
      return log ~= nil, log_err
    end

    -- Swaps `collected` for the bounded tail, seeded with the newest lines it
    -- kept. Never yields, so no line lands between the swap and the caller's
    -- next step.
    local function use_tail()
      if not collected then
        return
      end
      local newest, before = collected:newest()
      collected = nil
      tail = bash_log.new_tail(max_lines or FALLBACK_TAIL_LINES, max_bytes or FALLBACK_TAIL_BYTES, before)
      for _, line in ipairs(newest) do
        bash_log.tail_push(tail, line)
      end
    end

    -- Opens the output log and moves to the bounded tail. Safe to call again:
    -- the runtime may refuse a move after this ran, and the next press asks
    -- again. Returns true, or nil and the reason the command cannot move.
    local function enter_background()
      if not collected then
        return true
      end
      if finishing or finished then
        return nil, FINISHED_ERR
      end
      local opened, open_err = open_log()
      if not opened then
        return nil, open_err
      end
      if finishing or finished then
        return nil, FINISHED_ERR
      end
      use_tail()
      log:drain()
      return true
    end

    local function capture(line, bytes)
      if not has_output then
        has_output = true
        view:clear()
      end
      -- A bash inside a moved batch never runs its own hook, so its first
      -- output after the move does the same switch.
      if collected and ctx:backgrounded() then
        local entered, enter_err = enter_background()
        if not entered then
          maki.log.warn("bash: moved without an output log: " .. enter_err)
          use_tail()
        end
      end
      if collected and not log and not log_err and not collected:fits(bytes) then
        open_log()
      end
      if collected then
        collected:append(line, bytes)
      else
        bash_log.tail_push(tail, line)
      end
      if log then
        log:push(line .. "\n")
      end
      view:append(line)
    end

    local function final_output()
      if collected then
        return collected:result()
      end
      local text = output_limits.cut_middle(bash_log.tail_text(tail), max_lines, max_bytes)
      local dropped = bash_log.tail_dropped(tail)
      if dropped == 0 then
        return text
      end
      return earlier_note(log, dropped) .. "\n" .. text
    end

    -- The view ends on the log line the reply ends on: the UI repeats an
    -- error reply under a view that lacks the reply's last line.
    local function reply_text(llm_output)
      if log then
        local log_line = FULL_OUTPUT_LINE:format(log.path)
        view:append({ { log_line, "dim" } })
        llm_output = llm_output .. "\n" .. log_line
      end
      -- The model acts on the note, so the user gets to see what it was told.
      if file_note then
        view:append({ { file_note, "dim" } })
      end
      return table.concat(notes, "\n") .. (#notes > 0 and "\n" or "") .. llm_output
    end

    local function finish(exit_code)
      if finishing or finished then
        return
      end
      -- A stop landing while the log drains still has to answer for the
      -- call, so `finished` waits until the reply is on its way.
      finishing = true
      if log then
        pcall(log.drain, log)
      end
      if finished then
        return
      end
      finished = true
      local output = final_output()
      -- Full mode promises the whole output, so a cut there is an error, the
      -- way a `maki.fs` read past its limit is one.
      local over_full_limit = collected ~= nil and not max_bytes and collected:truncated()

      local is_error = exit_code ~= 0 or over_full_limit
      local llm_output
      if exit_code == 0 then
        llm_output = output == "" and "Exit code: 0" or output
      else
        if output == "" then
          llm_output = "Exit code: " .. exit_code
        else
          llm_output = output .. "\nExit code: " .. exit_code
        end
      end
      if over_full_limit then
        llm_output = llm_output .. "\n" .. output_limits.FULL_LIMIT_NOTE
      end

      if output == "" then
        view:clear()
        view:append({ { "No output", "dim" } })
      end

      if exit_code ~= 0 then
        view:append({ { "Exit code: " .. exit_code, "dim" } })
      end
      if over_full_limit then
        view:append({ { output_limits.FULL_LIMIT_NOTE, "dim" } })
      end
      local reply = reply_text(llm_output)
      view:finish()

      ctx:finish({
        llm_output = reply,
        is_error = is_error,
        body = buf,
        annotation = exit_code ~= 0 and EXIT_ANNOTATION:format(exit_code) or nil,
      })
    end

    view:append({ { "Waiting for output...", "dim" } })

    local job, err = maki.fn.jobstart(command, {
      cwd = workdir,
      env = { GIT_TERMINAL_PROMPT = "0" },
      max_line_bytes = max_bytes and math.max(max_bytes, LOG_LINE_BYTES),
      on_stdout = function(_, line, _, bytes)
        capture(line, bytes)
      end,
      on_stderr = function(_, line, _, bytes)
        capture(line, bytes)
      end,
      on_exit = function(_, code)
        finish(code)
      end,
    })
    if not job then
      return { llm_output = "error: " .. err, is_error = true }
    end

    ctx:on_background(function()
      local entered, enter_err = enter_background()
      if not entered then
        return nil, enter_err
      end
      return receipt(tail, log.path, max_bytes)
    end)

    -- Esc or deadline: hand back the lines streamed so far, so the model
    -- keeps what the user just watched instead of a bare error.
    maki.async.on_cancel(function(reason)
      if finished then
        return
      end
      finished = true
      local cut = partial.cut(view, final_output(), reason, timeout_secs, started_at)
      cut.llm_output = reply_text(cut.llm_output)
      ctx:finish(cut)
    end)

    -- Fails where background work is off (a zero --background-timeout), and
    -- then the command simply stays in the foreground.
    if input.background == true then
      local moved, move_err = ctx:background()
      if not moved then
        notes[#notes + 1] = FOREGROUND_NOTE:format(tostring(move_err))
      end
    end

    return nil
  end,
})
