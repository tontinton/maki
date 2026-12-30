local shorten_path = require("maki.shorten_path")

-- For paths the model reuses. Like `shorten_path`, but never starts with `~`:
-- Python and a quoted shell argument take that literally.
local function model_path(path: string): string
  local short = shorten_path(path)
  return short:sub(1, 1) == "~" and path or short
end

return model_path
