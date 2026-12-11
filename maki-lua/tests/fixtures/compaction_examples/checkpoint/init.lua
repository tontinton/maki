local P = require("prompts")

local function text_of(msg)
  local parts = {}
  for _, block in ipairs(msg.content) do
    if block.type == "text" then table.insert(parts, block.text) end
  end
  return table.concat(parts, "\n")
end

maki.api.set_slot("agent.compact", function(prev, req, ctx)
  local prompt = { P.template }
  if req.previous then
    local msgs = req:messages()
    req.input = table.move(msgs, #req.previous + 1, #msgs, 1, {})
    prompt = {
      "Current checkpoint:\n" .. text_of(req.previous[#req.previous]),
      P.update,
      P.template,
    }
  end
  if req.instructions then
    table.insert(prompt, "Additional instructions:\n" .. req.instructions)
  end
  req.system = P.system
  req.prompt = table.concat(prompt, "\n\n")
  local res = prev(req, ctx)
  res.messages = {
    { role = "user", display_text = "", content = { { type = "text", text = P.header } } },
    { role = "assistant", content = { { type = "text", text = res.summary } } },
  }
  res.resume = P.resume
  return res
end)
