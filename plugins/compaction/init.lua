-- A compaction writes a handoff checkpoint for the next context, and every
-- later compaction updates the previous checkpoint instead of re-summarizing
-- it. Disabling this leaves maki's short built-in texts, so compaction itself
-- stays on.

local P = require("compaction_prompts")

local function text_of(message)
  local parts = {}
  for _, block in ipairs(message.content) do
    if block.type == "text" then
      table.insert(parts, block.text)
    end
  end
  return table.concat(parts, "\n")
end

-- The anchor only pays when the prompt alone leaves room for the summary. An
-- oversized checkpoint would fail every overflow retry, so it stays in the
-- transcript and the summarizer reads it as conversation instead.
local function fits(req, prompt)
  return req:estimate(req.system .. "\n\n" .. prompt) + (req.window - req.usable) <= req.usable
end

maki.api.set_slot("agent.compact", function(prev, req, ctx)
  req.system = req.system or P.system
  if not req.prompt then
    -- Written before the instructions are read, so a dropped anchor leaves
    -- them unplaced and maki still appends them.
    req.prompt = P.prompt
    if req.previous and not req.input then
      local anchored = {
        P.lead .. "\n" .. text_of(req.previous[#req.previous]),
        P.update,
        P.prompt,
      }
      if req.instructions then
        table.insert(anchored, "Additional instructions:\n" .. req.instructions)
      end
      local prompt = table.concat(anchored, "\n\n")
      if fits(req, prompt) then
        local msgs = req:messages()
        req.input = table.move(msgs, #req.previous + 1, #msgs, 1, {})
        req.prompt = prompt
      end
    end
  end
  local res = prev(req, ctx)
  res.messages = {
    { role = "user", display_text = "", content = { { type = "text", text = P.header } } },
    { role = "assistant", content = { { type = "text", text = res.summary } } },
  }
  res.resume = P.resume
  return res
end)
