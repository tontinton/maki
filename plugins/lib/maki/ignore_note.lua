--!strict
local PASS_PATH = "Pass an ignored dir as path to search it."

local function ignore_note(): string
  if maki.fs.gitignore_default() then
    return "- Respects .gitignore and .ignore files. " .. PASS_PATH
  end
  return "- Includes gitignored files. Respects .ignore files. " .. PASS_PATH
end

return ignore_note
