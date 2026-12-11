local P = require("prompts")

maki.api.set_slot("agent.compact", function(prev, req, ctx)
  req.system = P.system
  req.prompt = req.instructions
      and P.user .. "\n\nAdditional instructions:\n" .. req.instructions
    or P.user
  local res = prev(req, ctx)
  res.messages = {
    { role = "user", content = { { type = "text", text = "What did we do so far?" } } },
    { role = "assistant", content = { { type = "text", text = res.summary } } },
  }
  res.resume = P.resume
  return res
end)
