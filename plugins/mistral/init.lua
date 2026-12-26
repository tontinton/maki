-- Mistral, as a declaration plus the hooks the openai codec cannot spell.

local parse = require("@maki/provider_parse")

local MODELS_PATH = "/models"
-- The billing endpoints sit in the versioned API, next to /models. The budget
-- needs the `see_org_inference_usage` permission, so its failure is a normal
-- "no allowance to show", not an error.
local SUBSCRIPTION_PATH = "/billing/subscription"
local BUDGET_PATH = "/billing/budget"
local SPENDING_LIMITS_PATH = "/billing/spending-limits/me"

-- Rows whose cards publish an effort ladder wider than the provider default,
-- as the API answers when asked: medium is refused outside Large 4, while
-- Mistral 5 and the GLM rows take low/high/max. The /models listing says
-- nothing about effort, so the knowledge rides on the row and narrows
-- `openai.thinking` for that model at request time; adaptive keeps the
-- dialect's high. Longest prefix first.
local LADDERS = {
  { "mistral-large-4", { supported = { "low", "medium", "high" } } },
  { "mistral-large-latest", { supported = { "low", "medium", "high" } } },
  { "mistral-5", { supported = { "low", "high", "max" } } },
  { "zai-glm-5", { supported = { "low", "high", "max" } } },
  { "zai-glm-latest", { supported = { "low", "high", "max" } } },
  { "glm-5-latest", { supported = { "low", "high", "max" } } },
  { "deepseek-", { supported = { "low", "high", "xhigh", "max" } } },
}

local function effort_ladder(id)
  for _, ladder in ipairs(LADDERS) do
    if id:sub(1, #ladder[1]) == ladder[1] then
      return ladder[2]
    end
  end
end

local function plan_name(subscription)
  local name = subscription and subscription.plan_name
  return type(name) == "string" and name or nil
end

-- Shared helpers for reading optional string fields and formatting money.
local function optional_string(value)
  if type(value) == "string" then
    return value
  end
  return nil
end

local function money(used, total, currency)
  if currency then
    return string.format("%.2f / %.2f %s", used, total, currency)
  end
  return string.format("%.2f / %.2f", used, total)
end

-- The monthly API allowance for studio keys. A budget of zero or less is no
-- allowance, and past 100% is billed instead of paused when pay-as-you-go is on.
local function budget_limit(budget)
  local detail = budget and budget.api_budget
  if type(detail) ~= "table" then
    return nil
  end
  local percentage = parse.as_f64(detail.usage_percentage)
  local initial = parse.as_f64(detail.initial_budget)
  if percentage == nil or initial == nil or initial <= 0 then
    return nil
  end
  local reset = optional_string(detail.reset_at)
  local currency = optional_string(detail.currency)
  local payg = detail.payg_enabled == true
  local used = initial * percentage / 100
  local detail_parts = { money(used, initial, currency) }
  if payg then
    table.insert(detail_parts, "PAYG on")
  end
  return {
    label = "Monthly API allowance",
    percentage = math.clamp(math.floor(percentage), 0, 100),
    reset_at = reset,
    detail = table.concat(detail_parts, ", "),
  }
end

local PERIOD_LABELS = {
  minute = "Minute",
  hour = "Hourly",
  day = "Daily",
  week = "Weekly",
  month = "Monthly",
  year = "Yearly",
  none = "Total",
}

-- Spending limits from `/billing/spending-limits/me`. Each limit has a period
-- (minute, hour, day, week, month, year, none), a period_count, and a product
-- scope (api, all, ...). We show the ones that gate API access, from both the
-- key's own limits and the owner's.
local function spending_limit(lim, scope)
  if type(lim) ~= "table" then
    return nil
  end
  local amount = parse.as_f64(lim.amount)
  local used = parse.as_f64(lim.used)
  local period = optional_string(lim.period)
  local product = optional_string(lim.product)
  if amount == nil or amount <= 0 or used == nil or period == nil or product == nil then
    return nil
  end
  if product ~= "api" and product ~= "all" then
    return nil
  end
  local percentage = used / amount * 100
  local currency = optional_string(lim.currency)
  local reset = optional_string(lim.resets_at)
  local period_count = parse.as_u32(lim.period_count) or 1
  local base = PERIOD_LABELS[period] or period
  local label
  if period_count > 1 then
    if period == "hour" then
      label = string.format("Every %d hours", period_count)
    elseif period == "day" then
      label = string.format("Every %d days", period_count)
    elseif period == "week" then
      label = string.format("Every %d weeks", period_count)
    elseif period == "month" then
      label = string.format("Every %d months", period_count)
    else
      label = string.format("%s (every %d)", base, period_count)
    end
  else
    label = base
  end
  label = string.format("%s API limit", label)
  if scope then
    label = string.format("%s %s", scope, label)
  end
  local detail = money(used, amount, currency)
  if lim.reached == true then
    detail = detail .. " (reached)"
  end
  return {
    label = label,
    percentage = math.clamp(math.floor(percentage), 0, 100),
    reset_at = reset,
    detail = detail,
  }
end

local function spending_limits(limits_body)
  local out = {}
  if type(limits_body) ~= "table" then
    return out
  end

  -- When an org or workspace cap blocks requests, show why first.
  local blocked = limits_body.blocked
  if type(blocked) == "table" then
    local api_block = blocked.api
    if type(api_block) == "table" then
      local message = optional_string(api_block.message)
      if message then
        table.insert(out, { label = "API blocked", detail = message })
      end
    end
  end

  local function collect(limits, scope)
    if type(limits) ~= "table" then
      return
    end
    for _, lim in ipairs(limits) do
      local entry = spending_limit(lim, scope)
      if entry then
        table.insert(out, entry)
      end
    end
  end

  -- The key's own limits.
  if type(limits_body.api_keys) == "table" then
    for _, key in ipairs(limits_body.api_keys) do
      if type(key) == "table" then
        collect(key.limits, "Key")
      end
    end
  end
  -- The owner's (account's) limits.
  if type(limits_body.user) == "table" then
    collect(limits_body.user.limits, "Account")
  end
  return out
end

-- PAYG status from the subscription response. Always shown when the field
-- is present, even without a budget.
local function payg_limit(subscription)
  if type(subscription) ~= "table" then
    return nil
  end
  local payg = subscription.payg_enabled
  if type(payg) ~= "boolean" then
    return nil
  end
  return {
    label = "Pay-as-you-go",
    detail = payg and "enabled" or "disabled",
  }
end

-- Mistral takes reasoning back as a `thinking` part at the front of the
-- assistant turn's `content`, not as the `reasoning_content` the codec writes.
-- A non-string `reasoning_content` is dropped.
local function convert_assistant_messages(messages)
  for _, message in ipairs(messages) do
    if type(message) == "table" and message.role == "assistant" then
      local reasoning = message.reasoning_content
      message.reasoning_content = nil
      if type(reasoning) == "string" then
        local thinking = { type = "thinking", thinking = { { type = "text", text = reasoning } } }
        local content = message.content
        if type(content) == "string" and content ~= "" then
          message.content = { thinking, { type = "text", text = content } }
        elseif type(content) == "table" and content[1] ~= nil then
          table.insert(content, 1, thinking)
        else
          message.content = { thinking }
        end
      end
    end
  end
end

-- Only chat-capable rows survive. `vision` defaults to off, where an unstated
-- `reasoning` stays unstated.
local function parse_model(m)
  local capabilities = type(m) == "table" and m.capabilities
  if type(capabilities) ~= "table" or capabilities.completion_chat ~= true or type(m.id) ~= "string" then
    return nil
  end
  return {
    id = m.id,
    context_window = parse.as_u32(m.max_context_length),
    supports_thinking = parse.as_bool(capabilities.reasoning),
    supports_vision = capabilities.vision == true,
    effort = effort_ladder(m.id),
  }
end

local opts = maki.api.register_options({
  responses_api = {
    default = false,
    type = "boolean",
    desc = "Use the Responses API (/v1/responses) instead of chat completions (/v1/chat/completions). Off by default while the path is still being tested.",
  },
})

maki.provider.register({
  slug = "mistral",
  display_name = "Mistral",
  codec = opts.responses_api and "openai-responses" or "openai",
  replay_reasoning = opts.responses_api,
  base_url = "https://api.mistral.ai/v1",
  api_key_env = "MISTRAL_API_KEY",
  login_url = "https://admin.mistral.ai/organization/api-keys",
  default_model = "mistral-5-flash",
  plans = {
    { key = "standard", display_name = "Standard", default_model = "mistral-5-flash" },
  },
  family = "generic",
  accepts_arbitrary_models = true,
  -- The /models listing only reports max_context_length; rows whose model card
  -- publishes an output cap state it themselves.
  max_output_tokens = false,
  context_window = 128000,
  aperture = { path_prefix = "/v1" },
  docs = {
    features = "`/usage` shows the plan, the monthly API allowance, and per-key spending limits. Budget and limits show only when the key has the `see_org_inference_usage` permission",
  },
  models = {
    {
      prefixes = { "mistral-5-flash", "mistral-5-0-flash" },
      tier = "strong",
      default = true,
      supports_vision = true,
      max_output_tokens = 262144,
      context_window = 1000000,
      pricing = { input = 0.21, output = 0.6, cache_write = 0.0, cache_read = 0.025 },
    },
    {
      prefixes = { "mistral-large-4", "mistral-large-4-0", "mistral-large-latest" },
      tier = "strong",
      supports_vision = true,
      context_window = 1000000,
      pricing = { input = 0.7, output = 2.1, cache_write = 0.0, cache_read = 0.07 },
    },
    -- Mistral Medium 3.5 retires 2027-04-30. The Mistral model deprecation
    -- mail from Oct 30 2026 names only `mistral-medium-3-5`, so re-check
    -- whether `-latest` and `-2604` survive before dropping this row.
    {
      prefixes = {
        "mistral-medium-latest",
        "mistral-medium-3.5",
        "mistral-medium-3-5",
        "mistral-medium-2604",
        "mistral-medium",
        "mistral-medium-3",
        "magistral-medium-latest",
      },
      tier = "strong",
      supports_vision = true,
      context_window = 262144,
      pricing = { input = 1.5, output = 7.5, cache_write = 0.0, cache_read = 0.0 },
    },
    {
      prefixes = { "zai-glm-5-4" },
      tier = "strong",
      family = "glm",
      supports_vision = true,
      max_output_tokens = 131072,
      context_window = 1000000,
    },
    {
      prefixes = { "zai-glm-latest", "zai-glm-5-3", "zai-glm-5", "glm-5-latest", "glm-5-latest-short" },
      tier = "strong",
      family = "glm",
      supports_vision = false,
      max_output_tokens = 131072,
      context_window = 1000000,
      pricing = { input = 1.4, output = 4.4, cache_write = 0.0, cache_read = 0.14 },
    },
    {
      prefixes = { "mistral-5-nano", "mistral-5-0-nano" },
      tier = "medium",
      default = true,
      supports_vision = true,
      max_output_tokens = 262144,
      context_window = 1000000,
      pricing = { input = 0.105, output = 0.3, cache_write = 0.0, cache_read = 0.0125 },
    },
    {
      prefixes = { "mistral-small-latest", "mistral-small-2603" },
      tier = "medium",
      supports_vision = true,
      context_window = 262144,
      pricing = { input = 0.15, output = 0.6, cache_write = 0.0, cache_read = 0.0 },
    },
    {
      prefixes = { "deepseek-v4-1-flash-1017" },
      tier = "medium",
      supports_vision = true,
      max_output_tokens = 131072,
      context_window = 1000000,
      pricing = { input = 0.3, output = 1.2, cache_write = 0.0, cache_read = 0.007 },
    },
    {
      prefixes = { "zai-glm-5-3-flash" },
      tier = "weak",
      default = true,
      family = "glm",
      supports_vision = true,
      max_output_tokens = 131072,
      context_window = 1000000,
      pricing = { input = 0.15, output = 0.5, cache_write = 0.0, cache_read = 0.03 },
    },
    {
      prefixes = { "ministral-14b-latest", "ministral-14b-2512" },
      tier = "weak",
      supports_vision = false,
      context_window = 262144,
      pricing = { input = 0.2, output = 0.2, cache_write = 0.0, cache_read = 0.0 },
    },
  },
  openai = {
    thinking = { dialect = "high-only" },
    -- Mistral's small models refuse reasoning whatever the model table says.
    thinking_overrides = { ["ministral-"] = "no" },
  },
  -- Mistral caches on the `prompt_cache_key` body field and routes a session
  -- to one backend by the `x-affinity` header; send both.
  session_id = { headers = { "x-affinity" }, body_field = "prompt_cache_key" },

  build_body = function(_, body)
    if type(body.messages) == "table" then
      convert_assistant_messages(body.messages)
    end
    return body
  end,

  -- Mistral's `/models` lists embedding, OCR and moderation models too, and
  -- names its fields its own way.
  list_models = function(ctx)
    local body, err = ctx.get_json(MODELS_PATH)
    if err then
      return nil, err
    end
    return parse.models(body, parse_model)
  end,

  -- The plan, the monthly API allowance, and per-key spending limits, read in
  -- one round trip. Neither needs another's answer. A failed subscription is
  -- the hook's error: the key is refused. The budget and spending limits are
  -- optional: a key without the usage permission, or a self-hosted platform
  -- without billing, answers without them.
  fetch_usage = function(ctx)
    -- gather keeps only each child's first return value, so a child answers
    -- with a single table rather than a (body, err) pair.
    local results = maki.async.gather({
      function()
        local body, err = ctx.get_json(SUBSCRIPTION_PATH)
        return { body = body, err = err }
      end,
      function()
        local body, err = ctx.get_json(BUDGET_PATH)
        return { body = body, err = err }
      end,
      function()
        local body, err = ctx.get_json(SPENDING_LIMITS_PATH)
        return { body = body, err = err }
      end,
    })
    local function unwrap(result)
      return result.ok and result.value or { err = result.err }
    end
    local subscription, budget, spending = unwrap(results[1]), unwrap(results[2]), unwrap(results[3])
    if subscription.err then
      return nil, subscription.err
    end
    local limits = {}
    local payg = payg_limit(subscription.body)
    if payg then
      table.insert(limits, payg)
    end
    if type(budget.body) == "table" then
      local limit = budget_limit(budget.body)
      if limit then
        table.insert(limits, limit)
      end
    end
    if type(spending.body) == "table" then
      for _, limit in ipairs(spending_limits(spending.body)) do
        table.insert(limits, limit)
      end
    end
    return { plan = plan_name(subscription.body), limits = limits }
  end,
})
