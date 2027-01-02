-- Synthetic: a provider declaration, its model listing hook, and web search.

local parse = require("@maki/provider_parse")
local synthetic_search = require("synthetic_search")
local truncate = require("@maki/truncate")
local ToolView = require("@maki/tool_view")
local output_limits = require("@maki/output_limits")

local SLUG = "synthetic"
local MODELS_PATH = "/models"
local SEARCH_TIMEOUT_SECS = 25
local REASONING_FEATURE = "reasoning"
local IMAGE_MODALITY = "image"
local OFF_EFFORT = "none"
local DEFAULT_TIER = "medium"
local opts = maki.api.register_options(output_limits.extend({
  search = {
    default = false,
    type = "boolean",
    desc = "Expose the synthetic_search tool. Needs SYNTHETIC_API_KEY or `maki auth login synthetic`.",
  },
}))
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

local function web_view_opts(ctx)
  local tol = ctx:tool_output_lines()
  return { max_lines = (tol and tol.web) or 3, keep = "head" }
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
  slug = SLUG,
  display_name = "Synthetic",
  codec = "openai",
  base_url = "https://api.synthetic.new/openai/v1",
  api_key_env = "SYNTHETIC_API_KEY",
  login_url = "https://synthetic.new",
  default_model = "syn:large:text",
  family = "synthetic",
  accepts_arbitrary_models = true,
  max_output_tokens = 32000,
  context_window = 128000,
  aperture = { path_prefix = "/v1" },
  docs = {
    features = "Reasoning effort (minimal, low, medium, high, xhigh, max), open-weight models, live prices and limits, web search",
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
})

if opts.search then
  maki.api.register_tool({
    name = "synthetic_search",
    kind = "fetch",
    description = "Search the web for real-time information using Synthetic's zero-data-retention search API.\n\n"
      .. "Needs SYNTHETIC_API_KEY or `maki auth login synthetic`.\n\n"
      .. "For time-sensitive queries, use today's date (see Environment).\n\n"
      .. "- Use for current events, documentation, APIs, or anything not in local files.\n"
      .. "- Prefer specific, targeted queries over broad ones.\n"
      .. "- Results include page titles, URLs, and content snippets.",
    schema = {
      type = "object",
      properties = {
        query = { type = "string", description = "Search query", required = true },
      },
    },
    permission = "net",
    permission_scopes = "query",
    -- research/general included so subagents keep web search now that the
    -- interpreter only exposes tools the host audience could see itself.
    audiences = { "main", "research_sub", "general_sub", "interpreter" },

    header = function(input)
      return input.query
    end,

    restore = function(_input, output, _is_error, ctx)
      return ToolView.restore(output, web_view_opts(ctx))
    end,

    handler = function(input, ctx)
      local query = input.query
      if not query then
        return { llm_output = "error: query is required", is_error = true }
      end

      local key, key_err = maki.provider.auth.key(SLUG)
      if not key then
        return { llm_output = "error: " .. tostring(key_err), is_error = true }
      end

      local payload, encode_err = synthetic_search.request_body(query)
      if not payload then
        return { llm_output = "error: failed to encode request: " .. tostring(encode_err), is_error = true }
      end

      local resp, err = maki.net.request(synthetic_search.ENDPOINT, {
        method = "POST",
        body = payload,
        headers = {
          ["Content-Type"] = "application/json",
          ["Accept"] = "application/json",
          ["Authorization"] = "Bearer " .. key,
        },
        timeout = SEARCH_TIMEOUT_SECS,
      })
      if not resp then
        return { llm_output = "error: " .. tostring(err), is_error = true }
      end
      if resp.status < 200 or resp.status >= 300 then
        return {
          llm_output = "error: HTTP " .. tostring(resp.status) .. ": " .. synthetic_search.error_text(resp.body),
          is_error = true,
        }
      end

      local text, search_err = synthetic_search.format_results(resp.body)
      if not text then
        return { llm_output = "error: " .. tostring(search_err), is_error = true }
      end

      local max_lines, max_bytes = output_limits.resolve(opts, ctx)
      return {
        llm_output = truncate(text, max_lines, max_bytes),
        body = ToolView.restore(text, web_view_opts(ctx)),
      }
    end,
  })
end
