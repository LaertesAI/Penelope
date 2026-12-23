# Penelope providers

The table in `core/src/providers.rs` has 37 entries: 1 for the `claude` command, 1 for the Laertes model gateway and
35 for HTTP endpoints (31 cloud endpoints with a key, 4 local servers). Every address and every variable name was read in the provider's own documentation, or in the
service's own model list, on 2026-11-24. OpenCode Go answered three live runs on that day; the other HTTP endpoints ran
against stand-in servers only.

## Commands

```bash
penelope providers                                  # the table, with "key set" or "no key" per entry
penelope models [PROVIDER]                          # the chat models the provider reports, with effort levels
penelope provider use groq                          # main model on Groq with the example model
penelope provider use anthropic --role weak --model claude-haiku-5-5
penelope provider use alibaba-intl --workspace llm-xxx --model qwen-plus
penelope provider use llamacpp --base-url http://localhost:8080/v1 --role scout
export GROQ_API_KEY=...                             # the key lives in the environment and nowhere else
```

`penelope setup` offers the same 37 entries and one more answer `custom` for any other address.
The full screen interface shows the same table with the command `/providers`. `penelope doctor` prints one line per model in use.

## Model lists from the provider

The model screen and `penelope models` ask the provider instead of relying only on the static catalog:

- OpenAI-compatible addresses: `GET BASE/models`, with `Authorization: Bearer KEY` when a key is set. OpenCode Go's
  endpoint is public; the other entries need their key.
- Anthropic: `GET BASE/v1/models`, with `x-api-key` and `anthropic-version`.
- `claude-cli`: there is no list endpoint behind the subscription command. The aliases `fable`, `opus`, `sonnet` and
  `haiku` always follow the provider; Penelope only starts the unmodified `claude` command and never reads its login.
- The answer is cached at `.penelope/models/<provider>.json`. The picker shows the cache at once and refreshes it in
  the background; when the provider does not answer, the cache or the static catalog stays in place and the screen
  names the source.
- The parser keeps chat models and drops embeddings, speech and image models. It takes `name`/`display_name` as the
  label and `capabilities.reasoning.effort` or `efforts` as the effort column when the provider sends one. Otherwise
  the per-family rules in `providers::efforts` decide, and a model with no known field shows `no effort` and receives
  no parameter.

## Kinds

| Kind | Request | Key header | Tool format |
|---|---|---|---|
| `claude-cli` | the official `claude` command as a child process | none, the command has its own login | MCP server `penelope mcp` |
| `openai` | `POST BASE/chat/completions` | `Authorization: Bearer KEY` | `tools` with `type: function`, answers carry `tool_calls` |
| `anthropic` | `POST BASE/v1/messages` | `x-api-key: KEY` and `anthropic-version: 2026-10-21` | `tools` with `input_schema`, answers carry `tool_use` blocks |
| `laertes` | a family name: none, the family is in training; any other model: `POST BASE/chat/completions` at the Laertes model gateway | `Authorization: Bearer` with the Laertes key or agent token | as `openai`; a family name is refused before a request |

## The table

<!-- providers:start -->
Generated on 2026-11-30 from `core/src/providers.rs` by a script, the two rows for the Alibaba plans added on 2026-12-23. **37 providers**: 1 through the `claude` command, 1 for the Laertes model gateway (and the families in training), 31 cloud endpoints with a key, 4 local servers. **32 catalog models**: 4 Claude models and 29 OpenCode Go models, 1 id in both lists. The table also names 30 distinct example models, so the code names 56 distinct model ids in all. Regenerate with `gen_providers.py REPO --inject docs/PROVIDERS.md`.

| Provider | Name for commands | Kind | How it connects | Base address | Example model |
|---|---|---|---|---|---|
| Claude subscription | `claude-cli` | `claude-cli` | CLI login: the `claude` command, no key | none | `sonnet` |
| Anthropic API | `anthropic` | `anthropic` | key in `ANTHROPIC_API_KEY` | `https://api.anthropic.com` | `claude-opus-5-5` |
| OpenAI | `openai` | `openai` | key in `OPENAI_API_KEY` | `https://api.openai.com/v1` | `gpt-6.2-astra` |
| Laertes models with your plan | `laertes` | `laertes` | the Laertes model gateway with the key of `penelope cloud login`; a family name is refused before a request | backend address plus `/api/v1/gateway` | `deepseek-v4.1-flash` |
| Perplexity | `perplexity` | `openai` | key in `PERPLEXITY_API_KEY` | `https://api.perplexity.ai` | `sonar-pro` |
| Cohere | `cohere` | `openai` | key in `COHERE_API_KEY` | `https://api.cohere.ai/compatibility/v1` | `command-r-plus` |
| DeepInfra | `deepinfra` | `openai` | key in `DEEPINFRA_API_KEY` | `https://api.deepinfra.com/v1/openai` | `meta-llama/Llama-3.3-70B-Instruct` |
| Nebius AI Studio | `nebius` | `openai` | key in `NEBIUS_API_KEY` | `https://api.studio.nebius.ai/v1` | `meta-llama/Llama-3.3-70B-Instruct` |
| Novita AI | `novita` | `openai` | key in `NOVITA_API_KEY` | `https://api.novita.ai/v3/openai` | `meta-llama/llama-3.3-70b-instruct` |
| Hyperbolic | `hyperbolic` | `openai` | key in `HYPERBOLIC_API_KEY` | `https://api.hyperbolic.xyz/v1` | `meta-llama/Llama-3.3-70B-Instruct` |
| Lambda Inference | `lambda` | `openai` | key in `LAMBDA_API_KEY` | `https://api.lambdalabs.com/v1` | `llama3.3-70b-instruct-fp8` |
| SambaNova | `sambanova` | `openai` | key in `SAMBANOVA_API_KEY` | `https://api.sambanova.ai/v1` | `Meta-Llama-3.3-70B-Instruct` |
| Nous Research | `nous` | `openai` | key in `NOUS_API_KEY` | `https://inference-api.nousresearch.com/v1` | `Hermes-3-Llama-3.1-70B` |
| GitHub Models | `github-models` | `openai` | key in `GITHUB_TOKEN` | `https://models.inference.ai.azure.com` | `gpt-4o` |
| OpenRouter | `openrouter` | `openai` | key in `OPENROUTER_API_KEY` | `https://openrouter.ai/api/v1` | `openai/gpt-5.2` |
| Alibaba Cloud Token Plan (Singapore) | `alibaba-token-plan` | `openai` | key in `DASHSCOPE_API_KEY` | `https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1` | `qwen4-max` |
| Alibaba Cloud Coding Plan (Intl) | `alibaba-coding-plan` | `openai` | key in `DASHSCOPE_API_KEY` | `https://coding-intl.dashscope.aliyuncs.com/v1` | `qwen4-max` |
| Alibaba Cloud Model Studio, Singapore | `alibaba-intl` | `openai` | key in `DASHSCOPE_API_KEY` | `https://{WorkspaceId}.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1` | `qwen4-max` |
| Alibaba Cloud Model Studio, Beijing | `alibaba-cn` | `openai` | key in `DASHSCOPE_API_KEY` | `https://{WorkspaceId}.cn-beijing.maas.aliyuncs.com/compatible-mode/v1` | `qwen4-max` |
| DeepSeek | `deepseek` | `openai` | key in `DEEPSEEK_API_KEY` | `https://api.deepseek.com` | `deepseek-flash` |
| Mistral | `mistral` | `openai` | key in `MISTRAL_API_KEY` | `https://api.mistral.ai/v1` | `mistral-large-latest` |
| Groq | `groq` | `openai` | key in `GROQ_API_KEY` | `https://api.groq.com/openai/v1` | `llama-3.3-70b-versatile` |
| Together AI | `together` | `openai` | key in `TOGETHER_API_KEY` | `https://api.together.ai/v1` | `MiniMaxAI/MiniMax-M3.1-Flash` |
| Fireworks AI | `fireworks` | `openai` | key in `FIREWORKS_API_KEY` | `https://api.fireworks.ai/inference/v1` | `accounts/fireworks/models/glm-5p3-flash` |
| Google Gemini | `gemini` | `openai` | key in `GEMINI_API_KEY` | `https://generativelanguage.googleapis.com/v1beta/openai` | `gemini-4-hydrogen` |
| xAI | `xai` | `openai` | key in `XAI_API_KEY` | `https://api.x.ai/v1` | `grok-4.7` |
| Cerebras | `cerebras` | `openai` | key in `CEREBRAS_API_KEY` | `https://api.cerebras.ai/v1` | `qwen-3.8-27b` |
| Moonshot (Kimi), international | `moonshot` | `openai` | key in `MOONSHOT_API_KEY` | `https://api.moonshot.ai/v1` | `kimi-k3.1-pro` |
| Moonshot (Kimi), mainland China | `moonshot-cn` | `openai` | key in `MOONSHOT_API_KEY` | `https://api.moonshot.cn/v1` | `kimi-k3.1-pro` |
| Zhipu (GLM), international as Z.ai | `zhipu` | `openai` | key in `ZAI_API_KEY` | `https://api.z.ai/api/paas/v4` | `glm-5.3` |
| Zhipu (GLM), mainland China | `zhipu-cn` | `openai` | key in `ZAI_API_KEY` | `https://open.bigmodel.cn/api/paas/v4` | `glm-5.3` |
| Hugging Face inference router | `huggingface` | `openai` | key in `HF_TOKEN` | `https://router.huggingface.co/v1` | `deepseek-ai/DeepSeek-V4.1-Flash` |
| OpenCode Go | `opencode` | `openai` | key in `OPENCODE_API_KEY` | `https://opencode.ai/zen/go/v1` | `mimo-v2.6-flash` |
| Ollama on this PC | `ollama` | `openai` | local server, no key | `http://localhost:11434/v1` | `qwen3:8b` |
| LM Studio on this PC | `lmstudio` | `openai` | local server, optional key in `LM_API_TOKEN` | `http://localhost:1234/v1` | `ibm/granite-4-micro` |
| llama.cpp server on this PC | `llamacpp` | `openai` | local server, optional key in `LLAMA_API_KEY` | `http://localhost:9931/v1` | `gpt-3.5-turbo` |
| vLLM on this PC | `vllm` | `openai` | local server, optional key in `VLLM_API_KEY` | `http://localhost:8000/v1` | `Qwen/Qwen2.5-1.5B-Instruct` |

An address with `{WorkspaceId}` needs `--workspace ID`: 2 entries, the two Alibaba regions.

Built-in catalog of `claude-cli` and `anthropic` (4 models):

| Model id | Name |
|---|---|
| `claude-fable-5-2` | Claude Fable 5.2 |
| `claude-opus-5-5` | Claude Opus 5.5 |
| `claude-sonnet-5-5` | Claude Sonnet 5.5 |
| `claude-haiku-5-5` | Claude Haiku 5.5 |

Built-in catalog of `opencode` (29 models):

| Model id | Name |
|---|---|
| `deepseek-v4.1-flash` | DeepSeek V4.1 Flash 1017 |
| `deepseek-v4-pro` | DeepSeek V4 Pro |
| `glm-5.3` | GLM-5.3 |
| `glm-5.3-flash` | GLM-5.3 Flash |
| `grok-4.7` | Grok 4.7 |
| `muse-spark-1.3-contributor` | Muse Spark 1.3 |
| `gpt-6-luna` | GPT-6 Luna |
| `gpt-5.6-luna` | GPT-5.6 Luna |
| `claude-haiku-5-5` | Claude Haiku 5.5 |
| `kimi-k3` | Kimi K3 |
| `kimi-k3.1-pro` | Kimi K3.1 Pro |
| `kimi-k2.7-code` | Kimi K2.7 Code |
| `minimax-m3.1-flash` | MiniMax M3.1 Flash |
| `minimax-m3` | MiniMax M3 |
| `mimo-v2.6-flash` | MiMo V2.6 Flash |
| `mimo-v2.6-pro` | MiMo V2.6 Pro |
| `qwen4-max` | Qwen4 Max |
| `qwen3.8-max` | Qwen3.8 Max |
| `qwen3.8-flash` | Qwen3.8 Flash |
| `qwen3.7-plus` | Qwen3.7 Plus |
| `gemini-4-argon` | Gemini 4 Argon |
| `gemini-decision-1` | Gemini Decision 1 |
| `gpt-6-luna-decision` | GPT-6 Luna Decision |
| `step-5-preview` | Step 5 Preview |
| `hy4` | Hy4 |
| `hy4-preview` | Hy4 Preview |
| `hy3` | Hy3 |
| `longcat-2.5` | LongCat 2.5 |
| `jev-1.14` | Jev 1.14 |

Every other provider reports its own list. `penelope models PROVIDER` asks the provider and caches the answer; the table names one example model per entry.
<!-- providers:end -->

## Sources

The page each address and variable name was read on, 2026-11-24. This list is kept by hand; the table above is not.

| Name | Source |
|---|---|
| `claude-cli` | `cli/src/backend.rs` of this repository |
| `anthropic` | https://platform.claude.com/docs/en/api/messages/create and https://platform.claude.com/docs/en/api/versioning |
| `openai` | https://developers.openai.com/api/reference/overview and https://developers.openai.com/api/docs/quickstart |
| `laertes` | `backend/docs/gateway.md` of the web repository; the eight families of `Laertes/README.md` are not trained |
| `opencode` | the model list and the error text of the service on 2026-11-24; needs `x-opencode-session` |
| `perplexity` | https://docs.perplexity.ai/api-reference/chat-completions |
| `cohere` | https://docs.cohere.com/docs/compatibility-api |
| `deepinfra` | https://deepinfra.com/docs/openai_api |
| `nebius` | https://docs.nebius.com/studio/inference/api |
| `novita` | https://novita.ai/docs/api-reference/model-apis-llm-create-chat-completion |
| `hyperbolic` | https://docs.hyperbolic.xyz/docs/getting-started |
| `lambda` | https://docs.lambdalabs.com/public-cloud/on-demand/api |
| `sambanova` | https://docs.sambanova.ai/cloud/docs/get-started/overview |
| `nous` | https://docs.nousresearch.com/docs/api-reference |
| `github-models` | https://docs.github.com/en/github-models/use-github-models/prototyping-with-ai-models |
| `openrouter` | https://openrouter.ai/docs/quickstart and https://openrouter.ai/docs/api/reference/overview |
| `alibaba-intl` | https://www.alibabacloud.com/help/en/model-studio/compatibility-of-openai-with-dashscope and https://www.alibabacloud.com/help/en/model-studio/first-api-call-to-qwen |
| `alibaba-cn` | https://help.aliyun.com/zh/model-studio/first-api-call-to-qwen and https://www.alibabacloud.com/help/en/model-studio/regions |
| `deepseek` | https://api-docs.deepseek.com/ |
| `mistral` | https://docs.mistral.ai/api/endpoint/chat |
| `groq` | https://console.groq.com/docs/openai and https://console.groq.com/docs/quickstart |
| `together` | https://docs.together.ai/docs/openai-api-compatibility |
| `fireworks` | https://docs.fireworks.ai/getting-started/quickstart |
| `gemini` | https://ai.google.dev/gemini-api/docs/openai |
| `xai` | https://docs.x.ai/docs/guides/chat-completions |
| `cerebras` | https://inference-docs.cerebras.ai/resources/openai |
| `moonshot` | https://platform.kimi.ai/docs/guide/start-using-kimi-api |
| `moonshot-cn` | https://platform.moonshot.cn/docs/guide/start-using-kimi-api |
| `zhipu` | https://docs.z.ai/guides/develop/openai/python |
| `zhipu-cn` | https://docs.bigmodel.cn/cn/guide/develop/openai/introduction |
| `huggingface` | https://huggingface.co/docs/inference-providers/index |
| `ollama` | https://docs.ollama.com/api/openai-compatibility |
| `lmstudio` | https://lmstudio.ai/docs/developer/openai-compat and https://lmstudio.ai/docs/developer/core/authentication |
| `llamacpp` | https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md |
| `vllm` | https://docs.vllm.ai/en/latest/getting_started/quickstart/ and https://docs.vllm.ai/en/latest/features/tool_calling/ |

## Notes per entry

- `perplexity`, `cohere`, `deepinfra`, `nebius`, `novita`, `hyperbolic`, `lambda`, `sambanova`, `nous` and
  `github-models` are OpenAI-compatible. The model names are examples from the provider's model list; a provider may
  retire one, so check the list before a run.
- `opencode`: the service requires an `x-opencode-session` header. `penelope provider use opencode` writes a constant
  one; the key is `OPENCODE_API_KEY`. The endpoint is OpenAI-compatible and supports tool calls. Prices in the model
  list are list prices, not a bill for the subscription.
- `laertes`: a model name other than a family goes to the Laertes model gateway, and its tokens count against the plan
  (see `docs/CLOUD.md`, Model usage). A family name (`Telemach 1`, `argos-1`) still puts the family into a role so the
  crew panel can show it in gold as `in training`; such a request is refused before it leaves the PC.
- `alibaba-intl` and `alibaba-cn`: the address holds the workspace of the account, written as `{WorkspaceId}`. The flag
  `--workspace ID` of `penelope provider use` fills it in. The page says a key from one region is rejected in another region with status 401.
- `alibaba-cn`: the English page lists Beijing with the Singapore host. The Chinese page shows `cn-beijing` 28 times,
  and the migration notice of the English page names `cn-beijing` too. The table follows the Chinese page and the migration notice.
- `deepseek`: the address ends without `/v1`, and Penelope adds `/chat/completions` to it.
- `xai`: the documentation of xAI carries the title "Chat Completions (Legacy)" for this endpoint.
- `groq`: the page lists 4 fields that return status 400: `logprobs`, `logit_bias`, `top_logprobs` and `messages[].name`.
  Penelope sends none of these 4 fields in a request.
- `huggingface`: the page limits this endpoint to chat. A suffix `:fastest` or `:cheapest` on the model picks the provider.
- `ollama`: the page says "Ollama ignores it" about the key, so the entry names no variable.
- `llamacpp`: the README gives 9931 as the default port and `--jinja` as the flag for tool calls. The server answers
  with the model it loaded, so the model name `gpt-3.5-turbo` of the README example is a placeholder.
- `vllm`: tool calls need the server flags `--enable-auto-tool-choice` and `--tool-call-parser`.
- `anthropic`: the example model is `claude-opus-5-5`, and the same reference page lists the smaller `claude-haiku-5-5`.

## Not confirmed

- The old Alibaba addresses `https://dashscope-intl.aliyuncs.com` and `https://dashscope.aliyuncs.com` have no entry.
  The documentation names both only as addresses to migrate away from. The flag `--base-url` can still set one of the 2 old addresses.
- The token `LM_API_TOKEN` of LM Studio appears in an example for the path `/api/v1/chat`. Its use on the path
  `/v1/chat/completions` was not found on the 2 pages read.
- Tool calls were found in the documentation of 10 of the 35 HTTP entries: `anthropic`, `openai`, `alibaba-intl`, `mistral`, `gemini`,
  `moonshot`, `zhipu`, `ollama`, `llamacpp` and `vllm`. For the other 23 HTTP entries no page on tool calls was read.
- DeepSeek documents a second address `https://api.deepseek.com/anthropic` in the format of the Messages API. Alibaba
  documents a path `/apps/anthropic` in the same format on its regions page. Neither has an entry, because the version header they accept was not looked up.
- Example models were copied from the pages on 2026-11-24. No request checked that an account can call them.

## How a key is handled

1. `config.json` stores the field `api_key_env` with the name of the variable, for example `GROQ_API_KEY`.
2. The key is read from the environment at the start of each request and goes into 1 header.
3. A value for `api_key_env` that is no variable name is ignored. The setup refuses such a value and stores nothing.
4. The body of every answer and every error text loses the key before any other code reads it.
5. `penelope providers` and `penelope doctor` print the variable name and "key set" or "no key".

The test `no_key_reaches_the_settings_the_transcript_or_any_stored_file` runs an endpoint that repeats the key 3 times.
After 2 turns it reads all files below `.penelope` and finds the key in none of them.

## Settings of an HTTP model

```json
{
  "main": {"kind": "anthropic", "base_url": "https://api.anthropic.com", "model": "claude-opus-5-5", "api_key_env": "ANTHROPIC_API_KEY"},
  "weak": {"kind": "openai", "base_url": "https://api.groq.com/openai/v1", "model": "llama-3.3-70b-versatile", "api_key_env": "GROQ_API_KEY"}
}
```

| Field | Kinds | Default | Meaning |
|---|---|---|---|
| `max_tokens` | anthropic, openai | 16000 for anthropic, unset for openai | upper limit of one answer |
| `api_version` | anthropic | `2026-10-21` | value of the header `anthropic-version` |
| `fallbacks` | anthropic | unset | sent as it is, with the header `anthropic-beta: server-side-fallback-2026-07-01` |
| `temperature` | openai | unset | sent only when set |
| `timeout` | anthropic, openai | 300 | seconds per request |

## Limits

- No real provider call was made, so all 22 HTTP entries are untested against their real endpoint.
- Answers arrive piece by piece for both HTTP kinds. `"stream": false` in the model entry asks for whole blocks.
- The `anthropic` kind sends no `temperature`, because API version `2026-10-21` answers that field with status 400.
- A refusal (`stop_reason: refusal`) ends the turn with its category. The field `fallbacks` is off by default and untested.
- The tool loop ends after 12 rounds for the main model and after 10 rounds for a scout.
- A status 429 or 5xx is tried again 2 times. The wait is the value of `retry-after`, else 2 and 6 seconds.
- MCP servers of plugins and ScreenCodec are connected for the `claude` command only.
- The history file `sessions/ID.history.json` holds the blocks of the model as they came, without the privacy filter.
  The provider needs these blocks back unchanged in the next request. Requests and tool results in that file passed the filter before.
- A session keeps its wire format: one stored as `openai` cannot go on as `anthropic` or through the `claude` command.

## Automatic model updates

`core/src/models.rs` merges the built-in table, the list each provider reports and the person's own entries (roles in
the config, `models.PROVIDER` lists). The reports are fetched in the background at most once per 24 hours and by
`penelope models refresh`: Anthropic `GET /v1/models` with paging, OpenAI-compatible `GET /models`, the local lists of
Ollama and LM Studio, OpenRouter with prices, and the `claude` command, which names the models of its login in the
answer to an `initialize` request (no model call, about 2 s; the account part of the answer is dropped). The cache is `~/.penelope/models-cache.json` (time, source, atomic write,
4 s timeout); offline keeps the old list. A model is marked new for 14 days, a vanished one is marked gone and never
removed from the config. On the first fetch only a model newer than every built-in one of its family is new. Embedding, audio, image and moderation models are left out. A newer model of the same family
comes as a hint; Penelope never switches the chosen model. The desktop reads `api::model_rows`
(new models first, each row with `new`) and calls `models::refresh_stale(ctx, seconds)` when the picker opens. Prices come only from the official documentation (2026-12-22: Fable 5.2 8/40, Opus 5.5 4/20,
Sonnet 5.5 2/10, Haiku 5.5 0.1/0.5 USD per MTok); a model without a documented price shows as unknown.
