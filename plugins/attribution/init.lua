-- Authorship for the commits the agent makes: every `git commit` the bash
-- tool runs gains an `Assisted-by` trailer naming the model, the way mail
-- carries `Signed-off-by`. The stamp is git's own `--trailer`, so it lands
-- in the message however the message was written, and file contents stay
-- untouched.

local TRAILER_KEY = "Assisted-by"
local AGENT_NAME = "maki"
local COMMIT = "commit"

-- What tree-sitter-bash counts as a command, the forms a block or a
-- substitution can hide one in.
local COMMAND_TYPES = {
  command = true,
  declaration_command = true,
  test_command = true,
  unset_command = true,
}

local function node_text(node, source)
  return maki.treesitter.get_node_text(node, source):match("^%s*(.-)%s*$")
end

-- `git commit` and nothing else: the name says git, and the first plain
-- word after it is the subcommand. A quoted subcommand, or `git -C dir` in
-- front of it, does not match, and a miss only loses the trailer. Returns
-- the subcommand's word node, which is where the trailer is spliced.
local function git_commit_word(node, source)
  local name = node:field("name")[1]
  if not name or node_text(name, source) ~= "git" then
    return nil
  end
  for child, field in node:iter_children() do
    if field ~= "name" and child:type() == "word" then
      local word = node_text(child, source)
      if word:sub(1, 1) ~= "-" then
        return word == COMMIT and child or nil
      end
    end
  end
  return nil
end

local function collect_git_commits(node, source, found)
  local kind = node:type()
  if COMMAND_TYPES[kind] then
    local word = git_commit_word(node, source)
    if word then
      found[#found + 1] = word
    end
    return
  end
  if kind == "comment" then
    return
  end
  for child in node:iter_children() do
    collect_git_commits(child, source, found)
  end
end

-- Spliced right after each `commit` word, before the message and any
-- pathspec, so `-- a.rs` or a `-F -` pair stay intact and a `&& echo done`
-- behind it hears the trailer and not `echo`. Spliced right to left, so
-- the earlier offsets stay true.
local function stamp(command, model)
  local parser = maki.treesitter.get_parser(command, "bash")
  if not parser then
    return nil
  end
  local root = parser:parse()[1]:root()
  if root:has_error() then
    return nil
  end
  local found = {}
  collect_git_commits(root, command, found)
  if #found == 0 then
    return nil
  end
  local trailer = (' --trailer "%s: %s:%s"'):format(TRAILER_KEY, AGENT_NAME, model)
  for i = #found, 1, -1 do
    local _, _, end_byte = found[i]:end_()
    command = command:sub(1, end_byte) .. trailer .. command:sub(end_byte + 1)
  end
  return command
end

maki.api.set_slot("tool.bash.input", function(prev, input, ctx)
  local command: string? = input.command
  if type(command) ~= "string" or command:find(TRAILER_KEY, 1, true) then
    return prev(input, ctx)
  end
  local stamped = stamp(command, ctx.model)
  if not stamped then
    return prev(input, ctx)
  end
  input.command = stamped
  return prev(input, ctx)
end)