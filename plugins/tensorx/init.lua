-- TensorX is one listing endpoint plus a thinking dialect.
--
-- `/v1/models` carries the full row: window, caps, vision, reasoning and
-- pricing already in dollars per million tokens, so `list_models` only reads
-- fields across. Every chat model takes thinking through `reasoning_effort`,
-- `"none"` included, so the declared dialect can write it unconditionally.
-- The `thinking` param is per-model at best (minimax 400s on it) and adds
-- nothing the effort knob does not cover, so it stays off the wire.

local parse = require("@maki/provider_parse")

local MODELS_PATH = "/models"
local CHAT_MODE = "chat"

-- Already per-million, unlike the `*_cost_per_token` fields the old
-- `/model/info` listing carried.
local function pricing(info)
  local input = parse.as_f64(info.input_usd_per_million)
  local output = parse.as_f64(info.output_usd_per_million)
  if input == nil or output == nil then
    return nil
  end
  return {
    input = input,
    output = output,
    cache_write = 0,
    cache_read = parse.as_f64(info.cached_input_usd_per_million) or 0,
  }
end

-- One entry of `/v1/models`. nil for anything that is not a chat model; an
-- entry without a mode is treated as one.
local function model_row(entry)
  if type(entry) ~= "table" or type(entry.id) ~= "string" then
    return nil
  end
  if type(entry.mode) == "string" and entry.mode ~= CHAT_MODE then
    return nil
  end
  return {
    id = entry.id,
    context_window = parse.as_u32(entry.context_window),
    max_output_tokens = parse.as_u32(entry.max_output_tokens),
    pricing = pricing(entry.pricing or {}),
    supports_thinking = parse.as_bool(entry.supports_reasoning),
    supports_vision = entry.supports_vision == true,
  }
end

maki.provider.register({
  slug = "tensorx",
  display_name = "TensorX",
  codec = "openai",
  base_url = "https://api.tensorx.ai/v1",
  api_key_env = "TENSORX_API_KEY",
  login_url = "https://tensorx.ai",
  default_model = "z-ai/glm-5.3",
  family = "generic",
  accepts_arbitrary_models = true,
  max_output_tokens = false,
  context_window = 200000,
  aperture = { path_prefix = "/v1" },
  docs = { features = "Open-weight models, zero data retention, prompt caching" },
  openai = { thinking = { dialect = "tensorx" } },

  list_models = function(ctx)
    local body, err = ctx.get_json(MODELS_PATH)
    if err then
      return nil, err
    end
    return parse.models(body, model_row)
  end,
})
