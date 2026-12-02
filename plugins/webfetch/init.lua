local VALID_FORMATS = { markdown = true, text = true, html = true }
local DEFAULT_FORMAT = "markdown"
local SKIP_TAGS = { "script", "style", "noscript" }
local MARKDOWN_SKIP_TAGS = { "script", "style", "noscript", "iframe", "object", "svg", "template" }
local CONTENT_ROOT_TAGS = { "main" }
local PROSE_TYPES = { "text/html", "text/markdown", "text/plain" }
local TEXT_TYPE_PATTERNS = { "^text/", "[/+]json", "[/+]xml", "javascript" }
-- Old servers label unknown files text/plain, so browsers sniff it (WHATWG MIME sniffing 7.2).
local SNIFFED_TEXT_TYPE = "^text/plain"
-- `read` cuts a line at 500 bytes by default, and a paragraph is one line.
local WRAP_BYTES = 400
local UTF8_CONTINUATION = "^[\128-\191]"
local FENCE = "^%s*[`~][`~][`~]"
local HEADING = "^#+ "
local UNWRAPPED = "^[|#]"
local NO_SESSION_ERR = "the call has no session"
local PAGE_EXT = ".md"
local PREVIEW_LINES = 20
local PREVIEW_BYTES = 2048
local OUTLINE_HEADINGS = 100
local SAVED =
  "Page saved to %s (%d bytes, %d lines). Search it with grep, or read the part you need with offset and limit. "
local SAVED_OUTLINE = SAVED .. "Headings by line:\n%s"
local SAVED_PREVIEW = SAVED .. "It starts with:\n%s"
local HEADINGS_LEFT_OUT = "\n[%d more headings, grep for '^#' to list them]"
local ACCEPT_HEADERS = {
  html = "text/html,*/*;q=0.5",
  text = "text/plain,text/html;q=0.9,*/*;q=0.5",
  markdown = "text/markdown,text/html;q=0.9,application/xhtml+xml;q=0.9,application/xml;q=0.8,*/*;q=0.5",
}

local truncate = require("maki.truncate")
local ToolView = require("maki.tool_view")
local output_limits = require("maki.output_limits")

local opts = maki.api.register_options(output_limits.extend({
  max_response_bytes = {
    default = 5 * 1024 * 1024,
    min = 1024,
    desc = "Stop reading a response after this many bytes, at most 64 MiB.",
  },
  max_inline_bytes = {
    default = 32 * 1024,
    min = 1024,
    desc = "A page longer than this is saved to a file, and the model gets its outline to read from.",
  },
}))

local function web_view_opts(ctx)
  local tol = ctx:tool_output_lines()
  return { max_lines = (tol and tol.web) or 3, keep = "head" }
end

local function is_prose(content_type: string): boolean
  for _, prose_type in ipairs(PROSE_TYPES) do
    if content_type:find(prose_type, 1, true) then
      return true
    end
  end
  return false
end

local function is_trusted_text(content_type: string): boolean
  if content_type:find(SNIFFED_TEXT_TYPE) then
    return false
  end
  for _, pattern in ipairs(TEXT_TYPE_PATTERNS) do
    if content_type:find(pattern) then
      return true
    end
  end
  return false
end

type Heading = { level: number, entry: string }

-- Breaks long lines, at a space where there is one, so `read` shows all of them, and notes where
-- each heading lands. Code blocks, table rows and headings stay as they are.
local function lay_out(text: string): ({ string }, { Heading })
  local lines: { string }, headings: { Heading } = {}, {}
  local fenced = false
  for line in text:gmatch("([^\n]*)\n?") do
    local _, marker_end = line:find(HEADING)
    if line:find(FENCE) then
      fenced = not fenced
    elseif not fenced and marker_end then
      headings[#headings + 1] = { level = marker_end - 1, entry = ("%d: %s"):format(#lines + 1, line) }
    end
    if not fenced and not line:find(UNWRAPPED) then
      -- Walks the line by index: copying the rest after every cut is quadratic,
      -- and a minified file is one line of megabytes.
      local pos = 1
      while #line - pos >= WRAP_BYTES do
        local space = line:sub(pos, pos + WRAP_BYTES - 1):match("^.*() ")
        local cut, skipped = WRAP_BYTES, 0
        if space and space > 1 then
          cut, skipped = space - 1, 1
        else
          -- Text written without spaces, like Chinese, is cut between characters.
          while cut > 1 and line:find(UTF8_CONTINUATION, pos + cut) do
            cut = cut - 1
          end
        end
        lines[#lines + 1] = line:sub(pos, pos + cut - 1)
        pos = pos + cut + skipped
      end
      line = line:sub(pos)
    end
    lines[#lines + 1] = line
  end
  return lines, headings
end

-- A changelog has hundreds of headings, most of them the same few sub-headings. The outline keeps
-- every level that fits, and the first level that does not fills the slots left over.
local function outline(headings: { Heading }): string
  local per_level: { [number]: number }, deepest = {}, 0
  for _, heading in ipairs(headings) do
    per_level[heading.level] = (per_level[heading.level] or 0) + 1
    deepest = math.max(deepest, heading.level)
  end
  local whole_levels, spare = 0, OUTLINE_HEADINGS
  while whole_levels < deepest and (per_level[whole_levels + 1] or 0) <= spare do
    whole_levels = whole_levels + 1
    spare = spare - (per_level[whole_levels] or 0)
  end
  local entries: { string } = {}
  for _, heading in ipairs(headings) do
    local cut_level = heading.level == whole_levels + 1
    if heading.level <= whole_levels or (cut_level and spare > 0) then
      entries[#entries + 1] = heading.entry
      spare = cut_level and spare - 1 or spare
    end
  end
  local left_out = #headings - #entries
  return table.concat(entries, "\n") .. (left_out > 0 and HEADINGS_LEFT_OUT:format(left_out) or "")
end

local fallback_page_seq = 0

local function page_name(ctx): string
  local call_id = ctx:tool_use_id()
  -- A call nested in a batch has no id of its own.
  if not call_id then
    fallback_page_seq = fallback_page_seq + 1
    call_id = ("webfetch-%d-%d"):format(os.time(), fallback_page_seq)
  end
  return (call_id:gsub("[^%w_%-]", "_")) .. PAGE_EXT
end

-- Returns the reply that stands in for a saved page, or nil plus an error.
local function save_page(ctx, text: string, max_lines: number?, max_bytes: number): (string?, string?)
  local session = ctx:session_id()
  if not session then
    return nil, NO_SESSION_ERR
  end
  local dir, dir_err = maki.session.data_dir({ session = session })
  if not dir then
    return nil, dir_err
  end
  local made, mkdir_err = maki.fs.mkdir(dir, { parents = true })
  if not made then
    return nil, mkdir_err
  end
  local path = maki.fs.joinpath(dir, page_name(ctx))
  local lines, headings = lay_out(text)
  local page = table.concat(lines, "\n")
  local written, write_err = maki.fs.write(path, page)
  if not written then
    return nil, write_err
  end
  if #headings > 0 then
    return SAVED_OUTLINE:format(path, #page, #lines, truncate(outline(headings), max_lines, max_bytes))
  end
  return SAVED_PREVIEW:format(path, #page, #lines, truncate(page, PREVIEW_LINES, PREVIEW_BYTES))
end

maki.api.register_tool({
  name = "webfetch",
  kind = "fetch",
  parallel = true,
  description = [[Fetch a URL and return its contents.

- Supports markdown (default), text, or html output formats.
- markdown and text keep only the page's <main> element when it has one, so navigation and footer links need html.
- HTTP URLs are auto-upgraded to HTTPS.
- Max response size is 5MB, max timeout is 120s.
- Best used inside code_execution with some truncation / filter to avoid context bloat.]],

  schema = {
    type = "object",
    properties = {
      { name = "url", type = "string", description = "URL to fetch (http:// or https://)", required = true },
      { name = "format", type = "string", description = "Output format: markdown (default), text, or html" },
      { name = "timeout", type = "integer", description = "Timeout in seconds (default 30, max 120)" },
    },
  },
  permission = "net",
  permission_scopes = "url",

  header = function(input)
    local fmt = input.format
    if fmt and fmt ~= DEFAULT_FORMAT then
      return input.url .. " [" .. fmt .. "]"
    end
    return input.url
  end,

  restore = function(_input, output, _is_error, ctx)
    return ToolView.restore(output, web_view_opts(ctx))
  end,

  handler = function(input, ctx)
    local url = input.url
    if not url then
      return { llm_output = "error: url is required", is_error = true }
    end

    local fmt = input.format or DEFAULT_FORMAT
    if not VALID_FORMATS[fmt] then
      return { llm_output = "error: unknown format: " .. tostring(fmt), is_error = true }
    end

    local max_lines, max_bytes = output_limits.resolve(opts, ctx)

    local resp, err = maki.net.request(url, {
      timeout = input.timeout or 30,
      max_bytes = opts.max_response_bytes,
      headers = {
        ["Accept"] = ACCEPT_HEADERS[fmt],
      },
    })
    if not resp then
      return { llm_output = "error: " .. tostring(err), is_error = true }
    end

    if resp.status < 200 or resp.status >= 300 then
      return { llm_output = "error: HTTP " .. tostring(resp.status), is_error = true }
    end

    local ct = resp.content_type or ""
    if ct:find("^image/") and not ct:find("svg") then
      return { llm_output = "error: image content cannot be displayed as text", is_error = true }
    end
    -- Like browsers, trust a declared text type: some pages embed NUL in inline scripts.
    -- Otherwise sniff, since PDFs and zips almost always have NUL, and the model can act on
    -- this error, not on a page of U+FFFD.
    local raw = resp.body
    if is_trusted_text(ct) then
      raw = raw:gsub("%z", "")
    elseif raw:find("\0", 1, true) then
      return { llm_output = "error: binary content (" .. ct .. ") cannot be displayed as text", is_error = true }
    end

    -- Decode before truncating, so the cut counts final bytes and not legacy ones that triple.
    local body = maki.text.to_utf8(raw)
    local is_html = ct:find("text/html") ~= nil

    if fmt == "markdown" and is_html then
      local converted =
        maki.text.html_to_markdown(body, { skip_tags = MARKDOWN_SKIP_TAGS, root_tags = CONTENT_ROOT_TAGS })
      body = converted or body
    elseif fmt == "text" and is_html then
      local stripped = maki.text.html_to_text(body, { skip_tags = SKIP_TAGS, root_tags = CONTENT_ROOT_TAGS })
      body = stripped or body
    end

    local llm_output
    local inline_bytes = max_bytes and math.min(max_bytes, opts.max_inline_bytes)
    if inline_bytes and #body > inline_bytes and fmt ~= "html" and is_prose(ct) then
      local save_err
      llm_output, save_err = save_page(ctx, body, max_lines, inline_bytes)
      if not llm_output then
        maki.log.warn("webfetch: page not saved, cutting it instead: " .. tostring(save_err))
      end
    end
    llm_output = llm_output or truncate(body, max_lines, max_bytes)

    return {
      llm_output = llm_output,
      body = ToolView.restore(body, web_view_opts(ctx)),
    }
  end,
})
