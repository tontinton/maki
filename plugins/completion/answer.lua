-- What the sources say to the word at the caret of a client.
--
-- The client draws the popup, takes its keys and ranks the files between two
-- answers. The host ranks the files of its folder. So all that is left here
-- is to ask the sources of other plugins and to give up on a slow one.

local Sources = require("sources")

local Answer = {}

Answer.SLOT = "completion.answer"
-- Files answer this one, which the host lists itself.
Answer.FILES = "@"

local opts = maki.api.register_options({
  max_items = { default = 10, min = 1, desc = "Rows the completion popup shows at once." },
})

-- A source that has not answered by then is left out. Its rows from the
-- keystroke before go too, so they cannot pass for current.
local SOURCE_WAIT_MS = 1000
-- The client asks again for what comes later than this, so a source that
-- answers at once is in the first answer and a slow one holds up no files.
local FIRST_WAIT_MS = 20
local POLL_MS = 5

-- The newest word of each client:
-- `{ nth, trigger, start, order, answers, waiting }`.
local views = {}

local function ask(req, sources)
  local mention = req.mention
  local prior = views[mention.client]
  local same = prior and prior.trigger == mention.trigger and prior.start == mention.start
  local view = {
    nth = mention.nth,
    trigger = mention.trigger,
    start = mention.start,
    order = {},
    answers = {},
    waiting = {},
  }
  views[mention.client] = view
  for i, source in ipairs(sources) do
    view.order[i] = source.name
    view.waiting[source.name] = true
    view.answers[source.name] = same and prior.answers[source.name] or nil
  end
  for _, source in ipairs(sources) do
    local name = source.name
    local function awaited()
      return views[mention.client] == view and view.waiting[name] ~= nil
    end
    local ctx = {
      trigger = mention.trigger,
      session_id = mention.session,
      cwd = req.cwd,
      cancelled = function()
        return not awaited()
      end,
    }
    Sources.ask(source, req.query, ctx, function(rows)
      if awaited() then
        view.waiting[name] = nil
        view.answers[name] = rows
      end
    end)
  end
  if #sources > 0 then
    maki.defer_fn(function()
      for name in pairs(view.waiting) do
        view.answers[name] = nil
      end
      view.waiting = {}
    end, SOURCE_WAIT_MS)
  end
  return view
end

-- {req} is a `FileSearch` of the protocol with its `mention`. The same one
-- asked again gets what came since. Nil when no source listens, so the client
-- opens no popup.
function Answer.to(req)
  local view = views[req.mention.client]
  if not view or view.nth ~= req.mention.nth then
    local sources = Sources.for_trigger(Sources.collect(), req.mention.trigger)
    if #sources == 0 and req.mention.trigger ~= Answer.FILES then
      return nil
    end
    view = ask(req, sources)
    local waited = 0
    while next(view.waiting) and waited < FIRST_WAIT_MS do
      maki.async.sleep(POLL_MS)
      waited = waited + POLL_MS
    end
  end
  local rows = Sources.merge(view.answers, view.order, view.waiting, opts.max_items)
  return {
    max_items = opts.max_items,
    -- An empty table would read as a map.
    rows = #rows > 0 and rows or nil,
    complete = next(view.waiting) == nil,
  }
end

return Answer
