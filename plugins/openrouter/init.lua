-- OpenRouter, as a declaration plus the one hook the openai codec cannot spell.

local parse = require("maki.provider_parse")

local MODELS_PATH = "/models"
local KEY_PATH = "/key"
local CREDITS_PATH = "/credits"
local MALFORMED_KEY_INFO = "openrouter: /key answered in a shape maki cannot read"
-- The key's spend windows, as the /key answer names them.
local SPEND_WINDOWS = {
  { label = "total", field = "usage" },
  { label = "today", field = "usage_daily" },
  { label = "week", field = "usage_weekly" },
  { label = "month", field = "usage_monthly" },
}
-- Budget layers by the scope /key names them, in enforcement order.
local BUDGET_LABELS = {
  workspace_default_member = "Workspace guardrail (member)",
  workspace_default_key = "Workspace guardrail (key)",
  member = "Member guardrail",
  api_key = "API key guardrail",
  workspace = "Workspace budget",
  key_limit = "Key limit",
}
local TEXT_MODALITY = "text"
local IMAGE_MODALITY = "image"
local REASONING_PARAMETER = "reasoning"

-- Lists are read as sets, with `pairs`: a null leaves a hole that would stop
-- `ipairs` early.
local function lists(modalities, wanted)
  for _, value in pairs(type(modalities) == "table" and modalities or {}) do
    if value == wanted then
      return true
    end
  end
  return false
end

-- Prices arrive per token as decimal strings. Routers like `openrouter/auto`
-- list `-1`, because the price depends on the pick, so a negative is unknown.
local function per_token(prices, key)
  local value = prices[key]
  if type(value) ~= "string" then
    return nil
  end
  local parsed = tonumber(value)
  if parsed and parsed >= 0 then
    return parsed
  end
end
local function pricing_of(prices)
  if type(prices) ~= "table" then
    return nil
  end
  return parse.pricing(
    per_token(prices, "prompt"),
    per_token(prices, "completion"),
    per_token(prices, "input_cache_write"),
    per_token(prices, "input_cache_read")
  )
end

-- The `reasoning` block in its three states: mandatory (always on, Off sends
-- nothing), default enabled (Off sends `none`) and default off (Off sends
-- nothing, any effort turns it on). Effort names go through as listed, and
-- maki drops the ones it has no level for.
local function effort_of(reasoning)
  if type(reasoning) ~= "table" then
    return nil
  end
  local supported = {}
  local listed = reasoning.supported_efforts
  for _, name in pairs(type(listed) == "table" and listed or {}) do
    if type(name) == "string" then
      table.insert(supported, name)
    end
  end
  return {
    supported = supported,
    send_off = reasoning.default_enabled == true and reasoning.mandatory ~= true,
  }
end

-- Only text-in, text-out models are listed.
local function parse_model(m)
  if type(m) ~= "table" or type(m.architecture) ~= "table" then
    return nil
  end
  local input, output = m.architecture.input_modalities, m.architecture.output_modalities
  if type(input) ~= "table" or type(output) ~= "table" then
    return nil
  end
  if not (lists(input, TEXT_MODALITY) and lists(output, TEXT_MODALITY)) then
    return nil
  end
  if type(m.id) ~= "string" then
    return nil
  end

  local effort = effort_of(m.reasoning)
  return {
    id = m.id,
    context_window = parse.as_u32(m.context_length),
    pricing = pricing_of(m.pricing),
    supports_thinking = effort ~= nil or lists(m.supported_parameters, REASONING_PARAMETER),
    supports_vision = lists(input, IMAGE_MODALITY),
    effort = effort,
  }
end

-- Money arrives as USD floats.
local function usd(value)
  local parsed = parse.as_f64(value)
  return parsed and string.format("$%.2f", parsed)
end

-- One row per budget layer that can refuse the key: guardrails, the workspace
-- budget, then the key's own cap, in the order enforcement checks them.
-- `resets_at` rides through as the ISO string; maki reads it into a timestamp.
local function budget_limits(info)
  local rows = {}
  for _, budget in ipairs(type(info.budgets) == "table" and info.budgets or {}) do
    if type(budget) == "table" then
      local limit = parse.as_f64(budget.limit_usd)
      local spend = parse.as_f64(budget.spend_usd)
      local remaining = parse.as_f64(budget.remaining_usd)
      local scope = budget.scope
      if limit and limit > 0 and spend and remaining and type(scope) == "string" then
        table.insert(rows, {
          label = BUDGET_LABELS[scope] or scope,
          percentage = math.clamp(math.floor(spend / limit * 100), 0, 100),
          detail = string.format("$%.2f left of $%.2f", math.max(remaining, 0), limit),
          reset_at = type(budget.resets_at) == "string" and budget.resets_at or nil,
        })
      end
    end
  end
  return rows
end

local function spend_limit(info)
  local parts = {}
  for _, window in ipairs(SPEND_WINDOWS) do
    local money = usd(info[window.field])
    if money then
      table.insert(parts, window.label .. ": " .. money)
    end
  end
  if #parts == 0 then
    return nil
  end
  return { label = "Spend", detail = table.concat(parts, ", ") }
end

-- The daily count of free-model requests. Every key gets one, and a paid key
-- can still spend into a 429 on it.
local function free_model_limit(info)
  local requests = info.free_model_daily_requests
  if type(requests) ~= "table" then
    return nil
  end
  local cap = parse.as_f64(requests.limit)
  if not cap or cap <= 0 then
    return nil
  end
  local used = parse.as_f64(requests.used)
  local remaining = parse.as_f64(requests.remaining) or (used and math.max(cap - used, 0))
  if not remaining then
    return nil
  end
  return {
    label = "Free models today",
    percentage = used and math.clamp(math.floor(used / cap * 100), 0, 100),
    detail = string.format("%d of %d left", math.floor(remaining), math.floor(cap)),
  }
end

-- The account balance from /credits. Remaining is purchased minus used, the
-- way OpenRouter defines it. An organization key is refused, so the caller
-- reads this one as optional.
local function credits_limit(body)
  local info = type(body) == "table" and body.data
  if type(info) ~= "table" then
    return nil
  end
  local total = parse.as_f64(info.total_credits)
  local used = parse.as_f64(info.total_usage)
  if total == nil or used == nil then
    return nil
  end
  return {
    label = "Credits",
    detail = string.format("$%.2f left of $%.2f", total - used, total),
  }
end

maki.provider.register({
  slug = "openrouter",
  display_name = "OpenRouter",
  codec = "openai",
  base_url = "https://openrouter.ai/api/v1",
  api_key_env = "OPENROUTER_API_KEY",
  login_url = "https://openrouter.ai/keys",
  default_model = "openai/gpt-5.5",
  family = "generic",
  accepts_arbitrary_models = true,
  max_output_tokens = 128000,
  context_window = 200000,
  aperture = { path_prefix = "/v1" },
  docs = {
    features = "300+ models behind one key, prompt caching, provider routing; "
      .. "`/usage` shows the balance, the key's spend, spending limits and free-model allowance",
    discovery_note = "Use any model id from [openrouter.ai/models](https://openrouter.ai/models), "
      .. "e.g. `openrouter/anthropic/claude-sonnet-4`.",
  },
  openai = {
    usage_cost = true,
    -- `prefer-high` is only for models the listing never described. Each listed
    -- model narrows it with the `effort` on its row.
    thinking = { dialect = "prefer-high", field = "reasoning.effort", requires_support = true },
    headers = { ["HTTP-Referer"] = "https://maki.sh", ["X-OpenRouter-Title"] = "maki" },
    -- Marks the whole prompt as cacheable, for the upstreams that only cache
    -- when asked to.
    extra_body = { cache_control = { type = "ephemeral" } },
  },
  session_id = { body_field = "session_id" },

  list_models = function(ctx)
    local body, err = ctx.get_json(MODELS_PATH)
    if err then
      return nil, err
    end
    return parse.models(body, parse_model)
  end,

  -- The key's spend and caps from /key, which any key can read, plus the
  -- account balance from /credits. The two go out together. A refused balance
  -- (an organization key) is dropped, not an error: the spend report stands.
  fetch_usage = function(ctx)
    -- gather keeps only each child's first return value, so a child answers
    -- with a single { body, err } table rather than a pair.
    local results = maki.async.gather({
      function()
        local body, err = ctx.get_json(KEY_PATH)
        return { body = body, err = err }
      end,
      function()
        local body, err = ctx.get_json(CREDITS_PATH)
        return { body = body, err = err }
      end,
    })
    -- gather wraps each answer in { ok, value, err }; unwrap puts the child's
    -- table back, or its thrown error as { err }.
    local function unwrap(result)
      return result.ok and result.value or { err = result.err }
    end
    local key, credits = unwrap(results[1]), unwrap(results[2])
    if key.err then
      return nil, key.err
    end
    local info = type(key.body) == "table" and key.body.data
    -- A 200 whose data is unreadable is thrown, not returned: a bare string
    -- beside nil reads as "no usage", and this is a shape error worth showing.
    assert(type(info) == "table", MALFORMED_KEY_INFO)
    local limits = {}
    local function add(row)
      if row then
        table.insert(limits, row)
      end
    end
    if not credits.err then
      add(credits_limit(credits.body))
    end
    for _, row in ipairs(budget_limits(info)) do
      table.insert(limits, row)
    end
    add(spend_limit(info))
    add(free_model_limit(info))
    return { limits = limits }
  end,
})
