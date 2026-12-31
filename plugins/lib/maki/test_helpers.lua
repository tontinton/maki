--!strict
-- Shared test helpers for Lua plugin specs.
--
-- Provides a lightweight test harness: `case` wraps each block in pcall so a
-- single failure does not abort the rest of the suite. Failures are collected
-- and surfaced by `report()` at the end.

local M = {}

local failures: { string } = {}

function M.case(name: string, fn: () -> ())
  local ok, err = pcall(fn)
  if not ok then
    table.insert(failures, name .. ": " .. tostring(err))
  end
end

function M.eq(actual: unknown, expected: unknown, msg: string?)
  if actual ~= expected then
    error((msg or "") .. "\nexpected: " .. tostring(expected) .. "\n  actual: " .. tostring(actual))
  end
end

function M.has(s: string, substr: string, msg: string?)
  if not s:find(substr, 1, true) then
    error((msg or "") .. "\nexpected to contain: " .. tostring(substr) .. "\n  actual: " .. tostring(s))
  end
end

local _tmpdir_counter = 0

function M.mktmpdir(prefix: string?): string
  _tmpdir_counter = _tmpdir_counter + 1
  local name = "/tmp/maki_"
    .. (prefix or "test")
    .. "_"
    .. tostring(os.clock()):gsub("%.", "")
    .. "_"
    .. _tmpdir_counter
  maki.fs.mkdir(name)
  return name
end

function M.rmtree(dir: string)
  maki.fs.rm(dir, { recursive = true })
end

-- A stand-in for `maki.ui.pick` that adds each list it opens to {lists}, so a
-- test plays the UI. A list has what the plugin told of it in `opts`, and
-- `closed` once the plugin closed it. `win:recv()` yields until the test
-- resumes the coroutine with an event, like the one `list:press()` makes.
function M.fake_pick(lists: { any }): (opts: any) -> any
  return function(opts)
    local list: any = { opts = opts, closed = false }
    function list:set_pick(change)
      for name, value in pairs(change) do
        self.opts[name] = value
      end
    end
    function list:recv()
      if self.closed then
        return nil
      end
      return coroutine.yield()
    end
    function list:close()
      self.closed = true
    end
    -- The first row with {label}, or nil.
    function list:row(label: string): any
      for _, row: any in ipairs(self.opts.rows) do
        if row.label == label then
          return row
        end
      end
      return nil
    end
    -- The event of {key} on the row with {label}, or on none without one.
    function list:press(key: string, label: string?, more: { [string]: any }?): any
      local row = if label then assert(self:row(label), label) else nil
      local event: any = { type = "pick", key = key, row = row, query = "" }
      for name, value in pairs(more or {}) do
        event[name] = value
      end
      return event
    end
    table.insert(lists, list)
    return list
  end
end

function M.report()
  if #failures > 0 then
    error(#failures .. " case(s) failed:\n\n" .. table.concat(failures, "\n\n"))
  end
end

return M
