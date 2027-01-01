-- What other plugins offer in the popup at the caret of the chat input, through
-- the `completion.sources` slot (see `sources.lua`).
--
-- The popup itself is the client's, which draws it, takes its keys and edits
-- its input box, so typing never waits for a plugin or a link. The host lists
-- the files and asks here for the rest (see `answer.lua`).

local Answer = require("answer")
local Sources = require("sources")

Sources.declare()
maki.api.declare_slot(Answer.SLOT, Answer.to)

-- Accepting writes a ranked file path into the input, where any plugin can
-- read it, so a caller has to be allowed to list files itself. The edit also
-- costs `session_read`, like reading the input. Enter sends the path only
-- when its writer could send a message, so that takes `agent` and
-- `session_write`. The callback holds only this list.
maki.api.register_action("accept", function()
  return maki.ui.action("completion_accept")
end, {
  capability = { "fs_read", "input", "session_read", "agent", "session_write" },
})
