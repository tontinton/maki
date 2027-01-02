-- Synthetic, as a declaration plus the one hook the openai codec cannot spell.

local parse = require("@maki/provider_parse")

local MODELS_PATH = "/models"
local REASONING_FEATURE = "reasoning"
local IMAGE_MODALITY = "image"
local OFF_EFFORT = "none"
local DEFAULT_TIER = "medium"
local FAST_PREFIX = "fast:"
local INFINITE_PREFIX = "infinite:"
local DEFAULTS = {
  ["syn:large:vision"] = true,
  ["syn:large:text"] = true,
  ["syn:small:text"] = true,
}

-- Prices arrive per token as strings like `$0.0000006`, or a bare `0`.
local function per_token(value)
  return tonumber((tostring(value):gsub("^%$", "")))
end

local function has(list, wanted)
  return table.find(list or {}, wanted) ~= nil
end

local function model_row(m)
  if type(m) ~= "table" or type(m.id) ~= "string" then
    return nil
  end
  local prices = m.pricing or {}
  local efforts = (m.reasoning_parameters or {}).efforts
  return {
    id = m.id,
    context_window = parse.as_u32(m.context_length),
    max_output_tokens = parse.as_u32(m.max_output_length),
    pricing = parse.pricing(
      per_token(prices.prompt),
      per_token(prices.completion),
      per_token(prices.input_cache_writes),
      per_token(prices.input_cache_reads)
    ),
    supports_thinking = has(m.supported_features, REASONING_FEATURE),
    supports_vision = has(m.input_modalities, IMAGE_MODALITY),
    -- The defaults keep the tier of their row below. Any other model without a
    -- tier would get one from its place in the list.
    tier = if DEFAULTS[m.id] then nil else DEFAULT_TIER,
    effort = efforts and { supported = efforts, send_off = has(efforts, OFF_EFFORT) },
  }
end

maki.provider.register({
  slug = "synthetic",
  display_name = "Synthetic",
  codec = "openai",
  base_url = "https://api.synthetic.new/openai/v1",
  api_key_env = "SYNTHETIC_API_KEY",
  login_url = "https://synthetic.new",
  default_model = "syn:large:text",
  family = "synthetic",
  accepts_arbitrary_models = true,
  supports_fast = true,
  fast_exclude_prefixes = { INFINITE_PREFIX, FAST_PREFIX .. INFINITE_PREFIX },
  max_output_tokens = 32000,
  context_window = 128000,
  aperture = { path_prefix = "/v1" },
  docs = {
    features = "Reasoning effort (minimal, low, medium, high, xhigh, max), fast mode, open-weight models, live prices and limits",
  },
  -- Aliases Synthetic repoints when its lineup changes. `list_models` fills in
  -- their prices and limits.
  models = {
    { prefixes = { "syn:large:vision" }, tier = "strong", default = true },
    { prefixes = { "syn:large:text" }, tier = "medium", default = true },
    { prefixes = { "syn:small:text" }, tier = "weak", default = true },
  },
  openai = {
    max_tokens_field = "max_completion_tokens",
    include_stream_usage = false,
    thinking = {
      dialect = "standard",
      effort = { supported = { "minimal", "low", "medium", "high", "xhigh", "max" } },
    },
  },

  list_models = function(ctx)
    local body, err = ctx.get_json(MODELS_PATH)
    if err then
      return nil, err
    end
    return parse.models(body, model_row)
  end,

  build_body = function(_, body, _, opts)
    local model = body.model
    if opts.fast and type(model) == "string" and model:sub(1, #FAST_PREFIX) ~= FAST_PREFIX then
      body.model = FAST_PREFIX .. model
    end
    return body
  end,
})
