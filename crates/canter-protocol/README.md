# canter-protocol

Shell sandbox approvals use `request.opened` with `kind.type: "sandboxApproval"` (P2-164).
The payload has the existing `ApprovalRequest` shape; `arguments.sandboxRequest` contains
`network` and canonical `writePaths`, and `arguments.justification` contains the reason.
Only one-time decisions are offered. Ordinary approvals keep `type: "approval"` unchanged.
Older clients decode the new type as Unknown and cannot show it as an ordinary command
approval; use an updated client to answer it. This differs from Codex's command approval
extensions because ignoring optional fields must never hide an expanded sandbox scope.

模型重试（P2-110）：新增 `modelRetry { id, error, willRetry, attempt, maxRetries, delaySeconds }`，
复用项目开始/完成事件。`error` 和 `willRetry` 对齐 Codex `rust-v0.163.0` 的 ErrorNotification；
canter 把提示作为项目持久保存，另外提供次数和等待秒数，支持快照、重放和导出。
回答/思考项目的可选 `status: interrupted` 仅标识断流出错重发而丢弃的半截；用户 Esc 打断照旧不加该字段，省略时保持旧会话的正常语义。
`BtwEvent` 增加 `retrying {message}` 和 `replace {text, interrupted}`，只给发起端，
不存盘；后者在重发前丢弃半截，或用提供方确认的内容更新私有回答。旧客户端忽略未知事件/项目。

只有公开协议类型、事件归并和类型导出；没有网络服务或 agent 循环。

工具图片（P2-130）：`fileRead`、`mcpToolCall` 的可选 `contentItems` 是图片引用数组，
每项为 `{type: localImage, path, name, mimeType, sizeBytes}`，path 只存会话副本文件名；
无图片省略，旧存盘缺省为空，旧客户端忽略。保留原来的 `content` / `result` 文字字段。
参考 Codex `rust-v0.163.0` 的 `DynamicToolCall.contentItems` 和 localImage；canter 用本地引用和
显示元数据替代内联 imageUrl，不改变原有 MCP result 字符串类型。项目仍走 item.started/completed，
快照、重放、多客户端和导出共用同一项目，终端不绘制图片。

后台命令：快照可选 `backgroundCommands`（旧数据默认空）；`backgroundCommand.updated`
事件更新其中按 id 对应的状态，`itemId` 关联原 `commandExecution` 卡片。工具调用完成后进程可以仍运行。
后台 shell 的 `item.completed` 使用 `status: completed`、`exitCode: null` 表示调用返回；进程状态及退出码以 `backgroundCommands` 为准，终端和导出按 itemId 叠加。启动失败仍使用失败态，不产生后台状态或完成通知。
后台开始和结束有事件，日志仅在服务端保留最近 1 MiB，不持续追加进事件文件。
`GET /v1/sessions/{id}/backgroundCommands` 返回 `{data:[...]}`；
`GET .../backgroundCommands/{commandId}` 返回 `{command, output, skippedBytes}`，不消费模型日志游标；
`POST .../backgroundCommands/{commandId}/stop` 或 `POST .../backgroundCommands/stop` 停单条或全部，返回列表。
`POST .../shellBackground {itemId}` 将指定前台命令转后台，回复 `{commandId, eventSeq}`；
命令已结束或 id 过期时 commandId 为 null，不会影响后来执行的命令；超过 8 条返回 conflict。
编号会话内从 1 起单调增加；startedAt/completedAt 为 Unix 毫秒，running 与可空 exitCode 表达状态。
服务端重启只恢复状态，不恢复进程和日志，残留运行条目转为已退出、退出码未知。
已完成命令仅最近 8 条保留日志，更早的输出回复说明已丢弃；重启后模型工具与 HTTP 均返回已恢复状态及输出不可用的说明。
新增 `backgroundCommandAction` 项目记录 shell_output / shell_stop 的有界结果；旧客户端跳过新项目和事件。
P2-101 增加 action 为 `monitor` 的工具记录，以及 `backgroundEvent {id, commandId?, text}` 项目。
后台完成或匹配输出的通知沿用 item.started / item.completed；自动叫醒轮沿用普通轮事件，
input 为空，没有 userMessage，clientName 为 background。每批可以有多张事件卡片，只有一个叫醒轮。
事件 id 同时关联私有模型历史，回退后补记沿用同一 id；重新打开、其它客户端和导出使用同一快照内容。
叫醒上限提示使用没有 commandId 的 backgroundEvent；空闲时附在最后一轮，不因此调用模型。
这些通知项目和自动开轮是 canter 在 Codex 会话→轮→项目结构上的扩展；旧客户端按 Unknown 跳过项目。
参考 Codex app-server v2 `rust-v0.163.0` 的稳定结构及字段名，独立编写，未复制源码。

## HTTP 对照

### TCP 与认证（P2-296）

本机 Unix socket 照旧不需要令牌。服务端可在 `config.json` 加
`"remote": {"listen": ["127.0.0.1:8787", "[::1]:8787"]}`，在回环 TCP 上提供同一套
HTTP + SSE 接口。地址必须是 IP 和端口，不接受主机名或非回环地址；不配置或列表为空时不开 TCP。
监听配置在服务端启动时生效，修改后用 `canter serve --replace`。canter 不提供 TLS；
远程部署由自建 VPS 上的 Caddy 负责 HTTPS，再经 SSH 反向隧道或 frp 转回这些本机端口。

每个 TCP 请求（包括 SSE、未知路径和不支持的方法）都必须带
`Authorization: Bearer <token>`。认证在路由、请求体解析和业务处理之前完成；缺失、错误、已撤销
或无法核对的令牌均返回 HTTP 401，`WWW-Authenticate: Bearer`，正文为
`{"code":"unauthorized","message":"unauthorized"}`，不创建会话或发出会话事件。
令牌不能通过 URL 参数传递。不加 CORS 头，也不拒绝带 `Origin` 的已认证请求。

令牌只能在服务端机器上管理，没有发放令牌的协议接口：

```text
canter remote token add <客户端名>
canter remote token list
canter remote token remove <客户端名>
```

`add` 只在标准输出打印一次随机 256 位令牌（无填充的 base64url）；同名时拒绝覆盖。
轮换时先用新名字发一个，客户端换好后撤销旧名字。`list` 只显示名字和创建时间。
`<CANTER_HOME>/remote-tokens.json` 是权限 0600 的数组，每条为 `{name, sha256, created}`；
`sha256` 是令牌文本的 SHA-256 小写十六进制摘要，`created` 为 RFC 3339 时间，不存明文。
令牌文件最多 1 MiB，超限更新报错并保留原文件。本机命令持有 `remote-tokens.lock`，通过同目录临时文件原子替换；客户端名限 1～128 字节，
不能含控制字符或首尾空白。认证用常量时间比较摘要，日志只记录客户端名。

服务端每次核对 Bearer 令牌时重读文件，不依赖修改时间缓存；TCP 开启时另每 250 毫秒检查一次，
撤销后新请求立即拒绝，已开的 SSE 主动结束，即使没有后续请求也能发现撤销。其他客户端令牌继续有效。
文件不存在表示没有令牌；格式损坏、读失败、不是当前用户所有的普通文件、符号链接或权限不是 0600 时，
所有 TCP 认证失败，并结束已有 SSE。本机 Unix socket 始终不受这些远程配置或令牌错误影响。

任意监听地址无效或端口绑定失败会关闭整组 TCP 监听，原因写入服务端日志。
`canter doctor` 的 `remote.listen` 检查显示实际监听地址或关闭原因，`remote.tokens` 显示令牌条数
或无法读取的原因；不显示令牌和摘要。TCP 连接开启 keepalive（空闲 30 秒、间隔 10 秒、3 次探测）。
替换进程沿用原来的服务端锁交接顺序：旧进程关闭 TCP 监听后释放锁，新进程再绑定同一端口。

### 响应压缩（P2-315）

客户端发送 `Accept-Encoding: gzip` 时，服务端对至少 32 字节的 JSON、文本等可压缩响应使用 gzip。
压缩后的响应带 `Content-Encoding: gzip`，省略 `Content-Length`。未发送该请求头时，响应正文照旧以原始字节传输。
Unix socket 和已认证的 TCP 请求遵循同一规则，TCP 认证失败的 401 响应不压缩。

所有 `text/event-stream` 事件流均不压缩，以便逐条交付事件和心跳。新增流式事件接口必须使用这个 content-type。
`workspace/download` 也跳过 gzip，以保留文件字节和 `Content-Length`。
服务端不支持压缩的请求体。

### Accounts (P2-203)

`info.features` includes `accounts`. Account commands use the local Unix socket;
every request and successful response includes `provider: "chatgpt"`. Unsupported
providers return `invalid_request` and `Providers: chatgpt`. These commands do not
change session settings, events, or SSE replay. All responses use `Cache-Control: no-store`.

| POST path | Request fields besides provider | Response |
| --- | --- | --- |
| `/v1/account/login/start` | `accountId?`, `backgroundConsent` (default false) | `loginId`, `authUrl` |
| `/v1/account/login/wait` | `loginId` | `loginId`, `success`, nullable `error` / `account`, `showPlanNotice` |
| `/v1/account/login/cancel` | `loginId` | `status: canceled / notFound` |
| `/v1/account/read` | none | `accounts`, nullable `currentAccountId` |
| `/v1/account/select` | `account` | same as read |
| `/v1/account/background` | `enabled` | same as read |
| `/v1/account/logout` | `account?` (default current) | `account`, `result: revoked / pending / noToken` |

`AccountInfo` has only `id`, nullable `email`, `status` (`loggedIn`,
`planNotAuthorized`, `needsLogin`, `signedOut`), `planAuthorized`,
`backgroundConsent`, and `pendingRevocation`. `planAuthorized` reports whether
the signed-in record currently permits plan use. It is false for unusable records.
`account` accepts an email, a one-based number from read's stable ID-sorted list,
or a local record ID. Ambiguous emails fail. Selection remains on a signed-out
record so logout without a selector can retry its pending revocation.

Start without accountId reuses the current registration if it needs sign-in,
has signed out, or lacks plan permission; otherwise it creates a new registration.
Successful sign-in selects the record and persists its explicit background consent.
Noninteractive CLI sign-in always sends false. This consent is independent of
OAuth scopes and permission mode; model request policy is outside this change.

The complete authorization URL, including OAuth state, is returned **only by
login/start to its caller**, for that terminal to open or display. It is never
retained in completion responses, session events, SSE, or logs. Codes and tokens
never cross the server boundary. Login IDs are random per-attempt capabilities;
wait and cancel require the ID received from start. Wait returns one private
completion result, up to the ten-minute login deadline; the result can be read
again for 60 seconds after completion. `showPlanNotice` is true for the first
plan-authorized sign-in on this installation; its marker survives logout/restart.

Logout immediately blocks credential use and preserves registration/host identity.
`pending` retains only a refresh token for revocation retries, with `signedOut`
status; `revoked` clears it, and `noToken` means no revocation was needed. A returning
login first attempts revocation of any old pending token, even if the remote
service still cannot confirm it, before replacing the registration's credentials.

Reference: Codex app-server v2 `rust-v0.163.0`, independently implemented. The
login ID, URL, completion fields, and cancellation status follow Codex. Provider,
record selection, background consent, pending revocation, and the first-plan
notice are canter extensions. A private HTTP wait response replaces Codex's global
login-completed notification because canter's SSE streams belong to sessions.
No API-key, device-code, or externally supplied token login variant is exposed.

`routes` 提供路径常量。`SessionPath` 和 `RequestPath` 对应路径参数；
表中的 Params 是 JSON 请求体（GET 是查询参数，空 Params 表示无参数）。

| 方法和路径常量 | Params | Response |
| --- | --- | --- |
| GET INFO | InfoParams | InfoResponse |
| GET MEMORIES | 会话 ID | MemoryListResponse |
| POST MEMORY_DELETE | MemoryDeleteParams | HTTP 204 |
| GET MODELS | ModelListParams | ModelListResponse |
| GET COMMAND_RULES | 无参数 | CommandRuleListResponse |
| POST COMMAND_RULE_DELETE | CommandRule | CommandRuleDeleteResponse |
| GET USAGE | 无参数 | UsageResponse |
| GET SESSION_USAGE | 无参数，SessionPath | UsageResponse |
| POST SESSIONS | SessionCreateParams | SessionCreateResponse |
| GET SESSIONS | SessionListParams | SessionListResponse |
| GET SESSION | SessionReadParams | SessionReadResponse |
| GET SKILLS | SkillListParams | SkillListResponse |
| POST RESUME | SessionResumeParams | SessionResumeResponse |
| POST INPUT | SessionInputParams | SessionInputResponse |
| POST BTW | SessionBtwParams | BtwEvent（私有 SSE data 帧） |
| POST INTERRUPT | SessionInterruptParams | SessionInterruptResponse |
| POST REQUEST | RequestResolveParams | RequestResolveResponse |
| PATCH SESSION | SessionUpdateParams | SessionUpdateResponse |
| POST COMPACT | SessionCompactParams | SessionCompactResponse |
| DELETE SESSION | SessionCloseParams | SessionCloseResponse |
| POST SESSION_TRASH | 无 | HTTP 204，无响应体 |
| GET EVENTS | EventsParams | EventsResponse（每个 SSE data 帧） |
| GET MANAGED_CLIENT | 路径 id，无请求体 | 独立保活 SSE，仅心跳注释 |
| DELETE MANAGED_CLIENT | 路径 id，无请求体 | HTTP 202，无响应体 |

### GET /v1/info

`InfoResponse` 的字段：

- `features`：可选字符串数组，每项是一项扩展能力（如 `review`、`addDirectories`、
  `managedClients`、`subagentTools`、`workspaceQueries`、`directoryListing`、`directoryDetails`、`directorySearch`、`directoryCreate`）。本版服务端总是给出；旧服务端省略或为 null，
  客户端缺少某项时不调用对应接口，按各节写的旧服务端行为处理。
- `limits`：可选对象。`limits.uploadMaxBytes` 是 `sessionFiles` 单个上传文件的字节上限，`limits.downloadMaxBytes` 是 `workspaceDownload` 单个下载文件的字节上限，本版均为 104857600（100 MiB）。旧服务端可省略下载上限或整个 `limits`。
- `instance`：运行中服务端的实例标识，与 `server.json` 的 `instance` 一致；重启后改变，用于判断是否连回同一服务端。
- `home`：passwd 中服务端用户的 HOME，供客户端缩写服务端路径。这两个字段在旧服务端可省略/null，本版总是返回；`home` 不随会话的 `env` 或配置覆盖改变。
- `serverVersion`：运行中服务端程序的版本。`server.json` 里同一个值叫 `version`：
  登记文件用 `version`，本接口用 `serverVersion`，两者是同一个服务端版本。
- `protocolVersion`：协议版本，等于 `PROTOCOL_VERSION`；`server.json` 里也叫
  `protocolVersion`，两边应一致。
- `sessions`：顶层会话的 `SessionSummary` 数组，不含子会话和回收站里的会话。
  每项有 `id`、`cwd`、`name`（无名时为 null）、`status`、`updatedAt`（Unix 毫秒）和
  `lastEventSeq`；`lastEventSeq` 是该会话的续传游标。`info` 本身没有全局序号，
  各会话自带游标，和 `GET /v1/sessions` 的 `data` 项相同。

### GET /v1/balance

`/v1/info.features` 含 `balance` 才能调用。服务端用当前生效的配置向 DeepSeek 官方查询，
每次现查，不缓存。没有请求参数。查询成功和失败都返回 HTTP 200，用 `BalanceResponse.status` 区分。

```json
{"status":"ok","provider":"deepseek","available":true,"balances":[{"currency":"CNY","total":"110.00","granted":"10.00","toppedUp":"100.00"}],"fetchedAt":1798285796911}
```

`provider` 固定为 `deepseek`。`available` 表示余额是否足够继续调用 API，取值为 false 时仍然算查询成功。
`balances` 是非空数组，`currency` 为 `CNY` 或 `USD`，两者可以同时出现。`total` 是总余额，
`granted` 是赠送余额，`toppedUp` 是充值余额，均保留上游的十进制字符串。`fetchedAt` 为取到余额时的 Unix 毫秒。

```json
{"status":"error","code":"timeout","message":"DeepSeek did not answer within 10 seconds."}
```

查不到时只返回 `status`、`code` 和一句英文 `message`，不填金额。

| `code` | 原因 |
| --- | --- |
| `notConfigured` | 没配官方 DeepSeek 或没有 API key |
| `authenticationFailed` | key 不能用作请求头，或官方返回 401、403 |
| `rateLimited` | 官方返回 429 |
| `timeout` | 10 秒内没读完官方响应 |
| `network` | 无法连接官方服务或传输失败 |
| `upstreamError` | 官方返回其他非 200 状态，`message` 含 HTTP 状态码 |
| `invalidResponse` | 响应超过 64 KiB、格式不对、余额列表为空或金额不是数字 |

`canter balance --json` 还会在本机服务端未运行时返回 `serverNotRunning`，在服务端缺少
`balance` 能力时返回 `serverTooOld` 和升级提示，其他连接问题返回 `serverUnreachable`。
这三个错误码只由命令生成。

### Managed terminal lifetime (P2-192)

`info.features` includes `managedClients`. Before opening any managed session,
connect `GET /v1/managedClients/{id}` with a fresh random ID for this terminal run.
IDs contain 1–128 ASCII letters, digits, `-` or `_`. The response is
`text/event-stream` with a heartbeat comment every second (including immediately
on connection); it has no session events, cursor or replay. Keep consuming it.
Multiple overlapping connections with the same ID share one lifetime; after the
last disconnect, a ten-second grace period starts. Reconnect within it to retain
ownership. Ordinary `/v1/events` streams, including `observe=true`, do not count.

Send `x-canter-managed-client: <id>` with `POST /v1/sessions`,
`POST /v1/sessions/{id}/resume`, and `POST /v1/sessions/{id}/fork` to claim the
opened session. A fork claims only its new session. The header is optional and
does not change any JSON fields. An unknown or exited owner returns `conflict`;
the lease must be established first. Claims remain across session switches.
Multiple managed terminals can explicitly claim the same session; any of them
exiting closes that session, even if ordinary terminals remain attached.

`DELETE /v1/managedClients/{id}` marks the owner exited and immediately returns
202. It is idempotent (unknown IDs also return 202). The server independently
closes the claimed instances through the existing session-close path, including
open requests already accepted but still finishing. Disconnecting the caller
does not cancel cleanup. The response acknowledges acceptance, not completion;
watch session events or read snapshots for completion. Grace expiry does the
same. An exited ID cannot reconnect or claim more sessions in this server.
Closing a stored instance does not close a later unmanaged resume of that ID.

Ownership and terminal IDs are memory-only; they never enter snapshots, events,
model context or session storage. Session close uses the existing `client_request`
reason. P2-172's ordinary subscriber lifecycle is unchanged: if it already emitted
`SessionEnd(client_exit)`, cleanup does not emit another End. Concurrent expiry
and client departure emit one End, with the reason of whichever path wins.

On server drain, lease expiry is disarmed and the usual shutdown path takes over.
After a server replacement, reconnect the lease and claim sessions when opening
them in the new instance; no ownership or unopened sessions are carried over.
No new drain/shutdown wait is added. These optional HTTP interfaces are canter
extensions; they preserve the existing Codex-style session JSON contracts.

协议版本为 `PROTOCOL_VERSION`。每个会话的持久事件序号从 1 开始，空快照的
`lastEventSeq` 为 0；时间为 Unix 毫秒。单会话命令回复的 `eventSeq` 指向
该命令对应的事件，取快照时与快照的 `lastEventSeq` 一致。`info` 和列表
没有全局序号，各个 `SessionSummary` 自带 `lastEventSeq`；SSE 每帧自带 `seq`。
事件序号和时间在 JSON / TypeScript 中都是 number；网页调用方使用 JS 安全整数范围。

命令规则管理（P2-156）：`GET /v1/commandRules` 返回 `{path, data:[{pattern, decision}]}`，
path 是服务端规则文件路径，pattern 是完整词前缀数组，decision 为 `allow` / `prompt` / `forbidden`。
`POST /v1/commandRules/delete` 接收 `{pattern, decision}`，返回 `{removed, message}`；
removed 是完全相同规则的删除条数，重复的一起删，不存在返回 0 和说明、仍成功。
删除与批准框永久放行共用写锁和原子替换（0600），坏文件返回错误且不覆盖。
列表沿用 Codex v2 的 data 结构，这两个全局接口是 canter 扩展；不改协议版本或旧接口。
按主控决定，按内容删除使用 POST，与停止后台命令一致，避免 DELETE 请求体的未定义语义及代理兼容问题。

空闲时 input 开新轮，忙时默认 `queue`，也可 `steer`。
点名用技能（P2-129）：`UserInput` 新增 `{ "type": "skill", "name": "example" }`，
用户后面的话仍用独立的 `Text`。参考 Codex `rust-v0.163.0` 的 Skill 输入，canter 不接收客户端路径，
由服务端查当前会话固定的技能列表并读取全文；不存在或不可读时返回 invalid_request，不开轮。
公开事件只含名字与用户文字，旧客户端按 Unknown 跳过 skill；全文与所属轮保存在私有模型历史，
压缩只补回仍有效的同名最近一次点用快照，回退、撤回同步移除，不在压缩时重新读文件。
`UserInput` 支持 `{ "type": "text", "text": "这是什么" }` 和
`{ "type": "image", "url": "data:image/png;base64,iVBORw0KGgo=", "name": "screenshot.png" }`。
图片沿用 Codex v2 的 image/url，`name` 是 canter 可选的显示文件名；不提供 detail，
只接收 base64 data URL，不抓取 HTTP 图片。声明的 MIME 必须和 JPEG/PNG/GIF/WebP 内容匹配。
保留 `{ "type": "localImage", "path": "/tmp/screenshot.png", "name": "screenshot.png" }`，
其中 path 明确指服务端机器上的路径，供本机外部集成使用；终端本机和远程一律交 image 内容。
服务端读取整条输入、校验图片格式、单张 8 MiB 和原图合计 64 MiB 上限后才接收，不限张数；
单张或合计超限分别返回说明原因的 invalid_request，不追加输入消息或事件。
仅 POST `/v1/sessions` 和 POST `/v1/sessions/{id}/input` 的请求体上限为
`ceil(64 MiB / 3) * 4 + 2 MiB`（91,575,640 字节），其他接口仍为原来的 2 MiB。
终端发送前检查相同上限，并检查 `/v1/info.features` 的 `imageData`；旧服务端缺此能力时
提示 `canter serve --replace`（远程提示在服务端机器升级），不回退提交路径。
事件仍用 localImage，path 是会话目录内的持久副本文件名，name 保留显示文件名。
此文件名以当前会话目录为基准解析，不能当作客户端工作目录里的本机路径重新提交。
存盘副本不可读时以 `[image unavailable: 名字]` 替代并发送 warning；请求不会因此失败。
纯文字输入的 JSON 不变；旧客户端用 Unknown 跳过新的图片种类。
排队成功先落盘并发送 `input.queued`，包含 `id`、`input`、`clientName`；
输入回复的 `eventSeq` 指向该事件，`turnId` 为空。快照的 `queuedInputs` 保留待执行输入。
开始对应轮时，`turn.started.inputId` 带排队输入 id，归并时将其移出队列。
非排队输入开始轮时 `inputId` 可省略或为空。`SessionInterruptParams.turnId` 是目标轮的前置条件。
打断可带 `retract: true`：服务端在会话锁内与首个模型输出竞争，尚无思考、回答或工具调用输出时
取消这一轮，回复 `retracted: true` 并发布 `turn.retracted { turnId }`；归并时整轮消失，不生成回退记录轮。
自动压缩在摘要首次实际输出前也允许撤回，取消后不保存压缩结果；手动 `/compact` 只做普通打断。
已经输出则回复 `retracted: false`，仍发布普通的 `turn.completed`（interrupted）。省略 `retract`
保持原有打断和回复格式。撤回通过追加模型历史过滤记录持久化，原事件和历史行不改；恢复后仍过滤该轮。
撤回时队列照普通打断以 `input.removed` 移出，发起终端保留并恢复这些输入，其他客户端只移除显示。
不认识 `turn.retracted` 的旧客户端跳过该事件，仍会显示旧轮。
`input.removed { inputIds, reason, turnId? }` 按 id 移出一个或多个排队输入；
reason 为 `steered`（插话消费）、`merged`（合并消费）、`interrupted`（打断丢弃）、
`closed`（关闭丢弃）。重复移出无影响，未知 reason 也按 id 移出。
`turnId` 在消费时指目标轮，丢弃时可省略；TypeScript 同样为可选属性。
忙时插话也先落盘 `input.queued`，回复的 `eventSeq` 指该事件、`turnId` 指当前目标轮；
只有实际进入上下文时才发送 `input.removed`，接收成功不等于模型已经看见。
手动压缩成功接收后立即回复：`eventSeq` 指独立压缩轮的 `turn.started`，
`turnId` 是该轮 id；旧回复可以没有此字段，省略时不序列化，TypeScript 为可选属性。
压缩结果看该轮的 `contextCompaction` 项目和 `turn.completed`，回复不等摘要结束。
压缩轮进行中的 `steer` 按 `queue` 处理，输入回复 `turnId` 为空，之后另开一轮。
批准和提问先到先得：后到的回答由服务端返回 `alreadyResolved: true` 和原处理事件序号，
不再产生一个处理事件。取消、超时的 `clientName` 可为空。
权限模式为 `alwaysAsk`、`askForExecution`、`autoReview`、`allowAll`；批准回答为
`accept`、`acceptForSession`、`acceptWithExecpolicyAmendment`、`decline`、`declineWithFeedback`、`cancel`。
shell 请求可带 `sessionPrefixes` 和 `proposedExecpolicyAmendment`，均为词前缀数组的列表，
客户端应逐条原样显示。永久批准回答带 `execpolicyAmendment`，必须与提议完全相同且决定为
`acceptWithExecpolicyAmendment`；缺失、不匹配或随其他决定发送均为 `invalid_decision`。
其他工具不带这些字段，旧客户端忽略新字段并滤掉未知决定；新客户端连旧服务端不显示永久选项。
保存失败请求仍等待；成功发通常的 request.resolved，并用 warning 事件提示保存路径。
比 Codex v2 多一层前缀数组以一次保存组合命令的多条规则，保留 canter 的字符串决定而非改成带内容对象。

`declineWithFeedback` 必须附带非空白的 `feedback` 字符串，其它 decision 不得带 feedback；
选项不在请求的 `availableDecisions` 内也返回 `invalid_decision`，请求保持等待。
说明原样保存在 `request.resolved.resolution.feedback`，归并到快照的可选
`approvalFeedback`（工具项目 ID → 说明），供重开及其它客户端显示，回退对话、撤回时移除已删项目的说明。
旧事件/快照缺少这些字段照旧可读；旧客户端滤掉未知选项，新客户端只显示服务端提供的选项。

解决请求的 `decision` 和 `answer` 都可省略，但必须恰好提供一个，且匹配请求类型。
普通批准发送 `{ decision, clientName }`，拒绝并说明另带 `feedback`；提问发送 `{ answer, clientName }`，其中 answer 为
`{ "type": "option", "label": "选项标签" }` 或 `{ "type": "text", "text": "自己写的一句话" }`。
选项标签必须在请求中，文字不能只有空白或包含换行。类型错、空回答、未知选项返回
`invalid_request`，请求、会话状态和事件序号不变；非法批准 decision 仍为 `invalid_decision`。
已处理请求沿用重复处理规则，后到的回答不覆盖原回答。
`request.resolved.resolution` 的提问结果是 `{ "type": "userInput", "answer": ... }`；
取消仍用 `cancelled`。等待问题沿用 `waiting_approval`，客户端由请求种类区分提示。
新的可选字段不影响旧批准请求；旧客户端遇到新种类按 Unknown 跳过。

`session.updated` 的 `settings` 是完整的公开设置（工作目录、名字、模型、思考档位、权限模式）。
创建会话、实际修改的 PATCH 成功后各写一条。PATCH 中省略/null 表示不修改字段。
PATCH 的 `name: ""` 清空会话名（快照中为 null），用于手动清名或自动撤销名字。
可选字符串 `expectedName` 是条件更新：空串预期无名，其它字符串预期当前名字完全相同；
不匹配时整个 PATCH 不做修改、不写事件，成功返回当前 `eventSeq`。省略/null 保留无条件更新。
`features` 的 `conditionalName` 表示支持这一条件；新终端的自动起名/撤销先查能力，
不支持时退回无条件更新。手动 `/rename` 不带条件，不新增存盘字段或标记文件。

`POST /v1/sessions/{id}/trash` 将整个会话目录移到 `<CANTER_HOME>/trash/<id>`（0700），
成功返回 204；保留原 DELETE 只关闭会话的含义。客户端连接、未结束的轮（含等批准/回答）、
排队输入、目标续跑、后台命令在跑或待唤醒或侧问存在时返回 `conflict`；目标已存在也返回 `conflict`，
需用户手动处理。服务端串行化删除与恢复、连接，并禁止关闭后写入。
回收站不参与列表、继续上次会话、预热、统计；读取、恢复已删除 id 返回 `session_not_found`。
`features` 的 `sessionTrash` 表示支持删除；终端在不支持时提示更新服务端。不提供恢复或自动清理。
`cwd` 同时出现在公开设置和会话摘要中，供显示、选择恢复目录；PATCH 不修改它。
环境变量只留在服务端内存中，供执行器和打开会话时的技能发现使用，不存盘，不进入事件、公开设置或快照。
创建请求不实现 Debug，调用方也不得记录其请求体。
新建请求的 `env` 可省略或为 null：使用服务端默认会话环境；显式映射整份使用、不合并默认值，
因此 `env: {}` 仍表示空环境。`features` 中的 `optionalSessionEnv` 表示支持这一语义。
默认环境以 passwd 的 HOME/USER/SHELL 加服务端进程环境启动交互式登录 shell（`-ilc`，最多 4 秒），
取包含交互配置中 PATH 的完整环境；启动失败、非零退出、超时、输出无效或超过 1 MiB 时，
退回非交互登录 shell（`-lc`，最多 2 秒），两级合计不超过 6 秒。
两级都失败则退回 passwd 加服务端进程环境。stdin 为 null，stdout 的启动横幅由环境标记隔开；
shell 退出后只留很短的输出读取宽限期，不等待后台进程关闭 stdout。
最后叠加 `config.json` 的 `session_env` 字符串映射，例如 `{"PATH":"/opt/bin:/usr/bin:/bin"}`。
环境名不得为空、含 `=` 或 NUL，值不得含 NUL，HOME/CANTER_HOME 覆盖必须为绝对路径。
覆盖项随配置重载，只影响之后未交 `env` 的新建/重新打开会话；这套探测只在服务端启动时进行一次。
探测结果仅在内存中，doctor 的 `session.environment` 报告所用级别和前级失败的固定原因，
不显示环境值或 shell 输出。
沙箱、技能、全局 AGENTS.md、`~`、命令、钩子和 LSP 都使用最终选定的同一份会话环境。
本机终端和 `canter exec` 仍发送原来的 `env`；`/new`、`/handoff`、计划开新会话复用新建请求，
子 agent 继承父会话已选定的环境。Rust 使用方保留原行为时将原映射包装为 `Some(env)`。
`reasoningEffort` 选用 Codex v2 创建/恢复/派生会话回复中的名字；Codex 的设置对象和
改设置参数用 `effort`。canter 统一使用明确表示推理强度的 `reasoningEffort`，
取值为 `none`、`low`、`medium`、`high`、`xhigh`、`max`，旧客户端把新值读作 Unknown。
`GET /v1/models` 可选的 `supportedReasoningEfforts` 和 `defaultReasoningEffort` 提供逐模型的支持列表和默认值；
字段缺省时仍为 `none/low/high/max` 和 `high`。创建时省略/null 使用模型默认；旧设置中缺少该字段仍按 `high` 读取。
服务端拒绝明确指定但当前模型不支持的档位；PATCH 换模型时若未指定档位且原档位不受目标支持，
改用目标默认，通过 `session.updated` 和既有 warning 事件提示。其余 PATCH 省略/null 不改，
修改后由下一次模型请求使用；摘要请求仍固定关思考。新字段在 TypeScript 中可选。
打开、恢复、分叉会话及应用热重载配置时，按当前模型核对存盘档位（Unknown 的有效值为 `high`）；
若有效档位不受支持，写入模型默认并发 `session.updated` 和 warning；支持时保持原样。
PATCH 没带档位时将 Unknown 写成 `high`；换模型时先按有效值判断，再按目标模型规则保留或改用默认，
只有实际换档才提示，不把解码兜底值 `unknown` 写回；此规则不改变权限模式的 Unknown 处理。
创建请求的 `model` 为空字符串时使用服务端配置里的默认模型；非空时使用请求指定的模型。
创建和 PATCH 的模型必须在可用列表内，否则返回 `invalid_request`，设置和事件序号不变；
恢复旧会话不检查其已存模型是否仍在列表中。

`GET /v1/models` 一次返回配置和当前 ChatGPT 账号目录中的全部可用模型，回复结构参考 Codex v2 `model/list`：
`{ "data": [{ "id": "deepseek-flash", "model": "deepseek-flash", "displayName": "deepseek-flash", "isDefault": true }], "nextCursor": null }`。
手写条目的 id、model、displayName 都是配置中的模型名；目录条目用路由名作为 id/model、目录 display_name 作为 displayName；isDefault 标记默认模型。
可选的 `inputModalities` 字段说明是否收图：`["text", "image"]` 或 `["text"]`。
旧回复不带该字段时，终端默认只有 deepseek-flash 收图。
`verified`、`missingCapabilities`、`fromCatalog` 和顶层 `catalogs` 均为可选的新目录元数据；旧客户端忽略。
本机列表无需分页；省掉的 Codex 模型字段和查询参数及理由逐项记在 DESIGN 第 8 条。

`GET /v1/sessions/{id}/skills` 返回打开会话时固定的技能，按名字排序，一次全部返回：
`{ "data": [{ "name": "tdd", "description": "Test-first development", "path": "/work/.agents/skills/tdd/SKILL.md", "source": "project", "modelInvocation": true }] }`。
`source` 为 `global`、`project` 或 Work 会话的 `bundled`，`path` 是 SKILL.md 的绝对路径。同名时项目技能优先，其次是全局技能，最后是程序自带的技能。
`modelInvocation: false` 表示技能禁止模型自行使用，但仍供 `/skills` 显示。
GET 不重新扫描，不发事件；修改技能在下次打开会话时才生效。未打开时返回
`session_not_resumed`，不存在时返回 `session_not_found`。该列表不存盘，读取错误只在
打开时沿用 warning 事件报告。与 Codex `skills/list` 的差异和理由见 DESIGN 第 8 条。

`GET /v1/usage` 按本机时区日期、模型汇总所有会话；`GET /v1/sessions/{id}/usage`
按模型汇总一个会话，不要求 resume。两者返回 `UsageResponse { data, total, lastTurnCost? }`。
每行有 `date?`、`model?`、`cachedInputTokens`、`uncachedInputTokens`、`outputTokens`
和 `cost: { usd, unknown, chatgptPlan? }`，其中 usd 是已知金额合计，unknown 表示含至少一笔未知金额，
chatgptPlan 为 true 表示还含有 ChatGPT 套餐 token；缺省为 false，不影响原有美元字段。
单会话行没有 date，合计没有 date/model；lastTurnCost 只在单会话存在已结束轮时提供。

`TokenUsage` 新增可选 `request: { model, startedAt, costUsd, billingKind? }` 和 `cost`。
request 是一次请求的已记金额，startedAt 是请求发出时刻（Unix 毫秒）；billingKind 为
`tokenMetered` 或 `chatgptPlan`，旧记录省略。套餐请求的 costUsd 为 null，但不计美元也不算未知；
按 token 计价的旧记录或新记录中，costUsd 为 null 仍表示未知，不能视为零或以后补价。
整个 request 缺失才是旧事件：服务端按当前单价、事件 timestamp 和此前最近一次 session.updated
的模型补算，不写回文件。cost 对应该 TokenUsage.total 的金额：session.usage 中是会话累计，
Turn.usage 中是该轮累计，含可选 chatgptPlan 标记。客户端显示服务端给出的金额，不取价、不自行估算；
旧客户端可以忽略这些字段，新客户端读旧服务端和旧存盘时按缺省 false 处理。
状态栏脚本的 JSON 在有套餐用量时增加可选 `chatgptPlan: true`，原 cost 字段含义不变。
`TokenUsage` 另有可选 `autoCompactTokens`：生效的自动压缩线（上下文占用超过它就压缩，见服务端的
`auto_compact_tokens`），供客户端显示离压缩还剩多少；旧事件没有这个字段，旧客户端可以忽略。

`POST /v1/sessions/{id}/resume` 的请求体可为 `{}` 或 `{ "env": { ... } }`，`env` 语义与新建相同；fork 复用此参数。也不实现 Debug、
不得记录请求体。服务端重启后，会话默认未打开；接着聊用新环境打开，并返回快照及其
`eventSeq`。已经打开时只返回当前快照，保留原环境。未打开时快照和事件直接从盘读取，
input、interrupt、批准回答、compact、PATCH、DELETE 返回 `session_not_resumed`，
客户端须先 resume；不存在的会话仍返回 `session_not_found`。

### 上下文查询

`GET /v1/sessions/{id}/context` 返回已打开会话当前装入的上下文估算；未打开时返回
`session_not_resumed`。查询不改变事件、存盘或模型请求。返回字段：

- `prefix`：`{kind, path, tokens}` 数组，按 `system`、`modelFamily`、`globalInstructions`、
  `skills`、`projectInstructions`（每个文件一行）、`environment` 排列；空段不出现，非文件段的 path 为 null。
  `system` 为固定提示词，`modelFamily` 为可选模型家族补充，`environment` 为打开会话时的环境。
  旧客户端将新增的 modelFamily、environment 读成 Unknown 并跳过。
- `skillCount`：模型可调用的技能数量；`toolCount`、`toolTokens`：工具定义数量及估算。
- `compactionTokens`：压缩摘要估算，未压缩时为 null。
- `messages`：`count`、`tokens`、`user`、`assistant`、`toolResults`、`images`；摘要单独统计。
- `estimatedTokens`：上述各项合计；`freeTokens`：窗口减估算值，最小为 0；
  `modelContextWindow`：窗口大小；`contextTokens`：与状态栏相同的最近普通请求实测占用，
  尚无用量记录时为 null；`autoCompactTokens`（可选，P2-79）：自动压缩线，和用量里的同名字段同一口径，旧服务端没有。

估算沿用压缩判断的字节启发式和图片固定估算；系统消息的角色、JSON 开销计入 system，
其余前缀段（含标签和段间空行）按追加前后的估算差分计入，保持总和一致。排队输入、尚未产生的工具结果和
输出预留不计入；实际下一次请求还可能因新输入、工具执行或压缩而变化。

### 沙箱状态（P2-166）

P2-198：新建、恢复和分叉请求接受可选 `sandboxDisabled`（缺省 false）。true 强制这次打开
不套沙箱；false 或省略按服务端配置，覆盖上次打开的选择，不从存盘权限档推导。子 agent
创建时继承父会话当时的沙箱选择（P2-289 起可能是还没生效的待生效选择，见下），不是父会话
此刻的实际状态；明确恢复子会话也采用本次打开的选择。`features` 增加
`sessionSandbox`；发送 true 前检查支持情况，避免旧服务端忽略它。交互终端和 exec 的
`--yolo` 在每次打开、派生和重连时携带这一选择，配置重读不会撤销豁免。

`settings.sandboxEnabled` 是可选布尔值，报告这个会话的模型命令是否套沙箱：服务端
打开或新建会话时按实际执行器写入，和存盘不同就追加 `session.updated`，因此
`canter serve --replace` 换了配置后，重开会话即可看到新值。旧服务端没有这个字段，
客户端不显示沙箱状态，不能当作开启。

`GET /v1/sessions/{id}/sandbox` 每次按当前状态现算，不进事件和存盘；未打开时返回
`session_not_resumed`。返回 `{ enabled, writable, readOnly, noAccess, network }`：

- `enabled` 为 false 时其余字段为空数组和 false。
- `writable`：cwd、新增目录、会话独占临时目录、Cargo 和 npm 的专用缓存，均为绝对路径；
  单条命令批准的 `writePaths` 和 Git 元数据目录不列。
- `readOnly`：原 `~/.cargo`、`~/.npm`；Git config 和 hooks 不按路径列出。
- `noAccess`：凭证目录、canter 状态目录和服务端保护路径，已在列出目录内的路径不重复。
- `network`：当前权限档下命令是否不经单次批准即可联网（只有 `allowAll` 为 true），
  切换权限档后再次查询即变。

沙箱起不来时 `enabled` 仍为 true（命令照样失败、不在墙外跑），只列 cwd 和新增目录。

P2-289：会话开着时用 `POST /v1/sessions/{id}/sandbox { enabled, confirmed? }` 切换这个会话的
沙箱，返回 `{ eventSeq }`。关闭必须带 `confirmed: true`，否则返回 `invalid_request`；开启不需要
确认。`features` 增加 `sessionSandboxSwitch`，客户端发送前检查，旧服务端没有这个接口。

- 只记本会话内存里的选择（按配置 / 强制开 / 强制关），不改 `config.json`、权限档和存盘，
  不影响别的会话。普通重开清掉选择、回到按配置；`sandboxDisabled: true` 仍强制关。
- 不当场换执行器，下一轮开始时应用。当前轮剩下的工具调用、已经在跑的子 agent 和后台命令
  保持原来的状态；之后新起的子 agent 继承新选择。
- `settings.sandboxEnabled` 和 `GET .../sandbox` 的 `enabled`、范围仍报告实际执行器。
  `GET .../sandbox` 另有可选 `pendingEnabled`：有待生效的切换时给出目标值，没有时省略。
- 快照顶层可选 `sandboxPending: bool`，只在目标和实际执行器不同时出现；存盘的会话没有它。
- 即时事件 `session.sandboxUpdated { pendingEnabled: bool | null }`，帧格式和提示建议一样
  （JSON `seq` 为 0、SSE 不带 `id:`、不存盘、不推进游标）；`null` 表示没有待生效的切换，
  下一轮更新 `sandboxEnabled` 时发出。和提示建议不同：重连或事件积压补读时，服务端补发内存里
  最新的一条（从没切换过的会话不补），客户端收到的旧通知一律以最新值为准，所以所有终端最后
  显示的待生效状态和服务端一致。

### 顺口问

`POST /v1/sessions/{id}/btw { "question": "问题原文" }` 不开轮、不排队，
响应是只发给本 HTTP 调用方的 `text/event-stream`。主线可以同时运行；请求复用当前
模型、思考档位、前缀、工具定义和已完整的历史，末尾追加问题原文。最后一组工具调用
尚有结果缺失时，连同这组已有的结果一并排除。模型返回工具调用也只结束这次回答，不执行工具。

帧为 `data: {"type":"delta","delta":"回答片段"}`，末尾为 `completed`、
`cancelled` 或 `error { message }`。这些帧没有 seq/id，不落盘、不重放，断开响应流
就取消本次 btw。问答不进入会话事件、模型历史或快照；错误也不改变主线状态。
空白问题返回 `invalid_request`，同一会话已有 btw 时返回 `conflict`；未打开时返回
`session_not_resumed`。关闭会话取消 btw 并等已收到的用量入账。

用量单独记为 `session.btwUsage { tokenUsage }`：total/cost 为会话累计，last/request
为本次请求，contextTokens 保留主线实测值。服务端汇总时不把它归入任何主线轮，
不改变 lastTurnCost。已有 `session.usage` 语义不变；旧客户端可跳过新事件。

### 交接

`POST /v1/sessions/{id}/handoff { "direction": "新会话要做的事" }` 沿用上述私有
`BtwEvent` SSE 和断流取消；direction 可省略或为空白，此时接着做当前任务。
只在已有对话、主线空闲、没有 btw 时接受；空会话返回 `invalid_request`，
主线在跑或等待批准/提问、已有私有请求时返回 `conflict`。生成期间主线输入、压缩和
设置更新也返回 `conflict`。主线请求的前缀、历史和工具定义原样保留，末尾追加英文
交接提示，要求用用户的语言只输出说明；不执行工具、不写问答历史或事件。
用量沿用 `session.btwUsage`，记入原会话，不改变 ctx。

终端收完非空说明后通过已有建会话接口创建同目录、模型、思考档位和权限模式的新会话，
input 不填，说明只放入本地输入框供用户修改后发送。取消、错误或空回答不切会话。
原会话保持打开，不保存会话父子关系。

### 审查轮

`GET /v1/info` 的可选 `features` 字符串数组从审查轮开始加入，含 `review` 表示支持审查轮；
之后各项扩展陆续加进这个数组（含义见上面 `features` 一条）。
终端每次发起 `/review` 先读取所连服务端的能力；缺省/null 或不含 review 时不发送，
提示运行 `canter serve --replace` 后重试。旧客户端可以忽略该字段。

`POST /v1/sessions/{id}/input` 可带 `review: "Review: uncommitted changes"` 或 PR 标题。
存在这个字符串即开启只读审查轮，省略/null 仍是普通输入。`QueuedInput` 和 `Turn`
带同一个可选字段，随队列、轮事件和快照保留；Schema 和 TypeScript 也标为可选，
旧客户端和旧存盘不必提供。审查输入即使指定 steer，也排队成为独立一轮。
`input` 和 userMessage 仍存完整审查要求、对象和 diff，模型回答沿用 agentMessage；
终端仅把这一轮的开头提示显示为 review 标题，后续插话正常显示。
write/edit 与白名单外 shell 直接返回 `review is read-only`，不产生批准请求，
会话权限模式与已有授权都不放行；轮结束后继续按原权限运行。
这是 canter 自定扩展，与 Codex 的差异见 DESIGN 第 8 条。

### 错误与 SSE

HTTP 错误统一返回 `ErrorResponse { code, message }`，不带成功回复的 eventSeq：

| code | HTTP 状态 | 用途 |
| --- | --- | --- |
| invalid_request | 400 | 请求格式、未知输入/权限模式或续传游标无效 |
| session_not_found / request_not_found | 404 | 会话或请求不存在 |
| turn_mismatch / session_closed / conflict | 409 | 目标轮不符、会话已关闭或状态冲突 |
| session_not_resumed | 409 | 会话尚未打开，请先用 resume 重新提供环境 |
| invalid_decision | 400 | 回答不在 availableDecisions 中（包括 Unknown） |
| internal | 500 | 服务端内部错误，message 不包含私有数据 |

`Unknown` 是旧客户端的解码兜底，不是服务端可执行的新权限或批准选项。
会话事件响应类型为 `text/event-stream`，每帧格式由 `sse_frame` 生成：

```text
id: 42
event: message
data: {"seq":42,"sessionId":"s1","timestamp":9,"type":"warning","message":"notice"}

```

`id:` 是该会话事件的十进制序号，`event:` 固定为 `message`，实际种类在 JSON 的 `type`。

提示建议是即时事件例外：`session.promptSuggestion {turnId, text}` 和
`session.promptSuggestionsReduced` 的 JSON `seq` 固定为 0，SSE 不带 `id:`。
只发送给当时已订阅的客户端，不存盘、不重放、不推进快照或重连游标；新客户端按事件类型
接收后单独处理，旧客户端按 Unknown 或旧游标跳过。`turnId: null` 表示无对话会话的 git 示例，
非空时仅适用于最近已完成的轮。输入参数可带 `fromSuggestion: true`，表示经 Tab / → 接受
（含编辑后）的建议，用于恢复服务端的建议频率；缺省 false，不存入对话。
`session.sandboxUpdated`（P2-289）用同样的帧格式，但重连时会补发最新值，见「沙箱状态」。
data 为单行 JSON，内容里的换行保持 JSON 转义；帧末两个换行。
续传严格取序号大于游标的事件。`Last-Event-ID` 存在时优先于查询参数 `after`，
否则用 `after`（默认 0）；空、负数、非十进制或溢出的 header 返回 invalid_request。
`resume_after` 实现这一共享规则。心跳可以是 SSE 注释，不占事件序号。

`GET /v1/events?session=<id>&observe=true` 只看事件，不登记为会话客户端。
缺省或 `observe=false` 仍按普通客户端计数；终端自己的订阅保持普通模式。
只看订阅与普通订阅的事件内容、补发、15 秒心跳和关闭会话处理相同，
但不延迟最后一个普通客户端离开后的 `SessionEnd(client_exit)`，
也不会在连上时触发 `SessionStart(resume)`。订阅存盘会话后，该会话被恢复时仍保持只看。

## 归并

流式客户端和存盘重放使用 `apply_event_mut(&mut snapshot, &event)` 原地归并，
所有会报错的条件在修改前校验，失败时快照不变；输出增量不会复制整份历史。
`apply_event(&snapshot, &event)` 保留为克隆加原地归并的便利接口。
`validate_event` 供存盘在写盘前校验；单条 append 在落盘成功后再原地归并。
必须按会话连续顺序使用；错会话、序号缺口和无效的已知项目增量返回错误。
已消费序号的重复事件返回原快照。未知字段忽略；各枚举新增值解码为 Unknown，
不会因为已知事件中出现新的状态、输入或回答而中断整条流。未知事件、项目和增量跳过，
但仍推进事件游标，以便继续处理后续已知事件。未知项目不加入各轮的项目列表。

`session.status` 是会话状态的唯一来源，不从项目状态推测。取值是 `starting`、`idle`、
`working`、`waiting_approval`、`error`、`closed`。`error` 是协议保留的取值，本版服务端
不会发出；客户端仍要能解码，按未关闭显示错误。模型请求出错时，这一轮以 `turn.completed`
的 `status: failed` 和该轮的 `error {message, additionalDetails}` 结束，之前另有一条
`error {error, willRetry: false, turnId}` 事件；随后 `session.status` 回到 `idle`，
会话照常可用：可以继续发输入（已排队的输入接着开下一轮）、回答请求和关闭，
不会因为出错变成 `closed`，也不需要重新 resume。可重试的模型错误先记 `modelRetry`
项目并重试（P2-110），重试期间会话仍是 `working`，重试都失败才按上面的方式结束这一轮。
`turn.completed` 只更新目标轮的 status/error/usage，忽略其 items/input/clientName，
因此生产者可以发送空 items，不必重复整轮输出。项目以 `item.*` 为准，
`item.completed` 携带完整最终项目并替换同 id 的项目。

进行中那一轮的用量（P2-194）也由归并填，事件不变：`session.usage` 到达时，若有进行中的轮，
把它的 `last` 加进这一轮 `usage.total`（没有就从 0 起），其余字段照这条事件，`cost` 不填；
和服务端给这一轮记的一样，只有这个会话自己的请求（`session.btwUsage` 不加，子 agent 的用量在子会话里）。
`turn.completed` 照旧用服务端给的整轮用量（含 cost）替换。客户端据此在干活时显示这一轮到目前的 token；
旧快照里进行中的轮没有用量，从读进来以后的请求加起。

用时（P2-43）由归并按事件自带的 `timestamp` 填，生产者不填，事件和存盘不变：
`Turn.startedAt`、`completedAt` 是 `turn.started`、`turn.completed` 的 Unix 秒；
`Turn.durationMs` 在 `turn.started` 置 0，之后每归并一条事件（不论种类）
就加上这条事件的时间戳减去快照 `updatedAt`（上一条事件的时间戳），
所以进行中也有值，是到最近一条事件为止的用时，结束后是整轮用时。
`reasoning` 项目的 `durationMs` 在它的 `item.started` 设为该事件时间戳减去快照
`updatedAt`（P2-58），把请求发出到第一个思考字到达的等待也算进去；之后只在它自己的思考增量上累加，
算到最后一条思考增量；`item.completed` 沿用已有的值，没见过开始的为空。
客户端中途读到的快照接着归并，和一次归并结果一样。时钟往回调的那一步按 0 算。
显示前先看轮或思考有没有结束。没有这些字段的旧快照、旧事件照样读，当作不知道；
读进来时已在进行中、没有用时的轮，结束后也不补。服务端崩溃后，没结束的轮在下次打开时
才补记为 interrupted，它的用时算到补记那一刻（含停机时间）。
待处理请求公共字段 id/turnId/createdAt 放在 PendingRequest 外层；
kind 内层为带 type 的 RequestKind，包含 approval、userInput 及未知种类的兜底。
批准内容包含 itemId/tool/arguments/availableDecisions，未知请求也能按外层 id 移除。
提问内容包含 itemId/question/options，每个选项是 label/description；一次一题、2–4 个选项。
对应的 `userInput` 项目保存 id/question/status 和可选 answer，答完后快照也能显示问答；
取消、关闭和重开会话时沿用批准的请求取消及未完成工具收尾规则。
待处理请求由 `request.opened` 加入、`request.resolved` 移除；对已移除请求重复处理
不会改变批准状态。若输入历史本身包含一条新的重复处理事件，只更新其游标和时间。

子 agent 请求转发（P2-178）：父会话和子会话同时打开时，子会话的 `request.opened` 和
`request.resolved` 还会在父会话里各写一条 `agent.request.opened` 和
`agent.request.resolved`，存盘、重放和 `seq` 都按父会话。
`agent.request.opened {agentId, agentName, request, cwd, item}`：`agentId` 是子会话 ID，
`agentName` 是它的显示名（没有名字时为 ID），`request` 沿用 `PendingRequest`，
`cwd` 是子会话的工作目录；`item` 只在批准、沙箱批准和计划批准时给出对应工具项目的快照，
提问和其它种类为 null，找不到项目时也为 null。
`agent.request.resolved {agentId, requestId, resolution, clientName}` 的 `resolution` 和
`clientName` 与普通 `request.resolved` 相同，取消、超时时 `clientName` 为 null。
父会话快照的 `agentRequests` 按到达顺序保存未回答的转发请求，每项为
`{agentId, agentName, request, cwd, item}`（旧存盘缺省为空）；同一 `agentId` 和
`request.id` 的 opened 覆盖旧项，resolved 按这两者移除。回答仍发往
`POST /v1/sessions/{agentId}/requests/{requestId}`，和回答子会话自己的请求一样，
`acceptForSession` 只作用于该子会话。重开父会话时，快照里残留的转发请求补发
`cancelled` 的 resolved（`clientName` 为 null）；父会话或子会话重新挂上时，子会话里
仍在等待的请求重新转发。旧客户端按 Unknown 跳过这两种事件。

`warning` 只供实时展示；最近的 `error` 和 `session.usage` 保存在快照中。
结束会话使用 `session.status: closed`，不删除存盘。事件和 `SessionSnapshot`
带可选的 `closeReason`：`clientRequest` 表示客户端 DELETE，`serverShutdown`
表示服务端停机（含升级）。归并保留当前关闭的原因；后续非 closed 状态清空原因。
字段缺失时不序列化，旧事件和快照没有该字段仍可读取；TypeScript 同样为可选属性。
终端连接新服务端时先读快照：停机关闭、无原因的旧会话，以及崩溃留下的非关闭状态
可自动 resume；客户端主动关闭或未知关闭原因保持关闭。用户主动 resume 不受此限制。

## 计划和待办（P2-34）

`Item::Plan` 的 JSON 为 `{ "type": "plan", "id": "…", "explanation": "…",
"plan": [{ "step": "…", "status": "inProgress" }], "status": "completed" }`，
沿用 `item.started` / `item.completed`；`explanation` 可省略。
`PlanStep.status` 是 `PlanStepStatus`：`pending` / `inProgress` / `completed`，
与协议其他枚举及 Codex v2 一样用 camelCase。模型的 `update_plan` 参数仍用
`in_progress`，由工具层转换。项目自己的 `status` 表示这次工具调用的结果。
每次成功更新整份替换；`SessionSnapshot::current_plan()` 取最后一个成功项目的步骤，
失败项目不替换清单，空数组表示清空，回退截断轮后恢复此前清单。

`settings.planEnabled` 是可选布尔值，报告服务端打开会话时冻结的开关；旧快照缺省
按开启处理，`false` 时客户端隐藏卡片和常驻清单。旧客户端忽略新设置，将 `plan`
项目读成 Unknown 跳过；未知步骤状态同样跳过。

## 重新生成

在 workspace 根目录运行：

```sh
CARGO_TARGET_DIR=$HOME/Developer/personal_projs/canter-worktrees/.target/main cargo run -p canter-protocol --bin export_protocol
```

也可以在 `--` 后传一个输出目录。`generated/protocol.schema.json` 是 schema 类型目录，
具体类型使用 `#/$defs/Event`、`#/$defs/SessionSnapshot` 等引用。
`generated/typescript/` 是 TypeScript 类型及协议版本。schema 描述当前已知的输出种类；
跨版本客户端仍必须在解码时跳过未知种类，不能把旧 schema 当作未来事件的严格白名单。
导出测试在临时目录生成、检查关键字段并与入库产物逐字节对比。

## MCP（P2-12）

`GET /v1/mcp` 返回 `McpListResponse { data }`：每项有 `name`、`connected`、`error`（无错误为
null）、`tools: [{ name, tool }]` 和 `warnings`。`name` 是给模型的完整工具名，`tool` 是原 MCP
工具名。此接口查询当前服务目录，已打开会话的工具快照不随它变化；不返回命令、地址、环境、
请求头。终端 `/mcp` 使用该接口。

`Item::McpToolCall` 序列化为 `mcpToolCall`，含 `id`、`server`、`tool`、`arguments`、`result`
（有界文字）和既有 `ItemStatus`。它通过既有 item.started / item.completed 发送，没有 MCP
专属增量事件。批准仍是 `ApprovalRequest`，tool 用完整 MCP 工具名，arguments 是调用参数；
客户端可从对应项目显示原始服务名/工具名。旧客户端按 Unknown 忽略新项目，其它字段含义不变。

## 搜网页（P2-106）

`webSearch {id, query, results, status, error?}` 沿用 item.started / item.completed，
结果为 `{title, url, date?, summary}`；date 未知时省略，error 只在出错时提供。
取消和超时用 failed，轮是否 interrupted 沿用现有机制。旧客户端按 Unknown 跳过。
参考 Codex app-server v2 `rust-v0.163.0` 的 webSearch、id/query；不带 action，
因为这里只搜索，打开页面由 web_fetch 执行。canter 增加既有 ItemStatus 和可选 error，
results 为统一的固定字段，区别于参考源码里可空的任意 JSON 结果，详见 DESIGN 第 8 条。
批准仍为 `ApprovalRequest {tool: "web_search", arguments: {query, count?}, ...}`，
acceptForSession 放行本会话的所有搜索查询。

## 网页抓取（P2-13）

新增 `Item::WebFetch`，序列化为 `webFetch`，字段为 `id`、完整 `url`、有界文字 `result`、
既有 `ItemStatus`，另有可选 `resolvedUrl`（规范化后的实际网址）。`url` 保留原串，
规范化不同时才带 resolvedUrl；缺少此字段的旧项目仍可读取。沿用 item.started / item.completed，
无专属增量事件。失败原因放在 result，
取消和超时的项目状态为 failed，一轮是否 interrupted 沿用现有取消机制。
批准仍是 `ApprovalRequest { tool: "web_fetch", arguments: { url, resolvedUrl? }, ... }`，完整网址不截断；
acceptForSession 的授权范围为该网址的规范化主机名及有效端口，客户端需明确显示该范围。
与 Codex 的 webSearch 不同，webFetch 只取指定网址，不带搜索动作或查询/来源列表。
旧客户端按 Unknown 忽略新项目，已有协议字段和历史文件格式的含义保持不变。

## 回退（P2-23）

- `GET /v1/sessions/{id}/rewind`：`{ data: [{ turnId, input, fileCount }] }`，最新轮在前。
- `POST /v1/sessions/{id}/rewind/preview`：接受 `SessionRewindParams`，回复
  `{ lastEventSeq, files: [{ path, delete, externalChange, externalChangeUnknown, unavailable }] }`，
  不改会话或文件。`delete: true` 表示删除，false 表示恢复；`externalChangeUnknown` 表示
  最近写入内容超限，无法确认有没有外部修改，仍可经确认后回退。`unavailable` 是不可恢复原因或 null。
- `POST /v1/sessions/{id}/rewind`：`{ beforeTurnId, rewindFiles, rewindConversation,
  confirmedExternalChanges?, lastEventSeq }`，两个 rewind 开关至少一个为 true。
  `confirmedExternalChanges` 是用户确认过的外部修改路径列表，缺省为空；无法比较的路径也须确认。
  `lastEventSeq` 来自预览，执行必传，预览请求可省略。执行时重新比较：会话序号不一致、
  外部修改或无法比较的路径有任何一项不在确认列表中，均返回 conflict，文件和对话不变，客户端重新预览并确认。
  会话正在工作时也返回 conflict；边界已被压缩或退掉返回 turn_mismatch。
  回复 `{ eventSeq, input }`，退对话时 input 是所选轮的原输入，否则为空。
- `session.rewound { beforeTurnId, rewindConversation, record }`：退对话时删除快照中目标轮
  及其后的轮，再附加无输入的结果记录轮；只退文件时保留对话，附加记录轮。记录轮不进模型历史。

只参考 Codex `rust-v0.163.0` 的 `thread/revert.beforeTurnId`，没有复制代码。
与 Codex 的差异：canter 也恢复自己的 write/edit 文件，提供预览和外部修改确认，日志只追加。

加目录（P2-118）：会话设置和创建参数的可选 `additionalDirectories` 保存额外目录，缺省为空。
PATCH 的可选 `addDirectories` 仅追加，省略或空数组保留原列表；服务端按会话 cwd / HOME
解析相对路径和 `~/`，要求目录存在，规范化符号链接后去掉 cwd 和已有目录覆盖的项。
一批路径全部有效才更新，完整列表随 `session.updated` 持久化并同步给所有客户端。
`GET /v1/info.features` 增加 `addDirectories`，新终端加目录前检查它；旧客户端忽略新字段。
目录用于模型上下文、`@` 引用和 askForExecution 的文件修改批准边界；与 Codex v2 的
`sandboxPolicy` 中 `type: workspaceWrite` 的 `writableRoots` 不同，不引入沙箱，也不改变 shell 批准规则。
acceptForSession 沿用按工具名放行 write/edit。详见 DESIGN 第 8 条。

计划模式（P2-103）：PATCH 的可选 `planMode` 独立于 `approvalPolicy`，会话设置同时保存
`prePlanApprovalPolicy`；缺少 planMode 按 false，false 序列化时省略。`planApproval` 请求带
`itemId/plan/approvalPolicy`，以 `RequestResolveParams.plan` 的
`{decision: implement | clearContext | keepPlanning, approvalPolicy, feedback?}` 回答，
与 decision/answer 互斥。结果为 `ApprovalResolution::Plan`；`planProposal` 项目保存
Markdown 全文和 answer，`blocked` 状态表示计划模式硬挡。退出模式取消待答方案，晚答返回
alreadyResolved。clearContext 正常结束原轮，由作答客户端按普通创建接口新建同目录会话、
带所选权限和整份方案作为 input；其它客户端和 /resume 仍可读取原会话。
原轮结束前通过 InputRemoved/interrupted 撤掉未消费的插话和排队，作答客户端等待
TurnCompleted 后将撤回内容放到新会话草稿。Plan 中不带 planMode 的 approvalPolicy
更新同时更新 prePlanApprovalPolicy，保持计划模式；下一次批准的默认权限跟随它。

## LSP diagnostics (P2-134)

The `lsp` info feature advertises these canter extensions to the session → turn → item structure:

- `GET /v1/sessions/{id}/languageServers` returns `{data: LanguageServer[]}`.
- `GET /v1/sessions/{id}/diagnostics` returns `{data: DiagnosticFile[]}` from the current bounded cache, revalidated against the documents. Reading it does not consume model delivery.
- `POST /v1/sessions/{id}/languageServers/{serverId}/stop` and `.../retry` return the server list. `serverId` is an opaque session subscription ID for one configured server and project root. Stop releases this session's subscription; other sessions keep their shared process. Retry reattaches and synchronizes, without restarting a healthy shared server.

`LanguageServer` carries `id/name/root/state/reason?/rssBytes?/sharedReferences/updatedAt`.
States are `starting/running/stopped/unavailable/reconnecting`; unknown values decode as `Unknown`.
The `languageServer.updated {server}` event updates the optional `languageServers` snapshot field.
Only state, reason or subscriber-count changes generate events. RSS queries use the latest sample;
sampling alone never appends a permanent event. On session restore, previous running state becomes
`reconnecting`, without retaining a PID, memory reading or pending diagnostic delivery.

`diagnostics` items use `item.started/completed`. Fields are
`id/sourceItemId?/status/files/totalCount/shownCount/omittedCount/resolvedCount?`.
`sourceItemId` refers to the file-change tool item. A completed `pending` item is immutable;
later results create another item in the currently active turn. Idle arrivals update the cache only.
Status is `pending/available/unavailable/timedOut`, independent of the successful file-change status.
`totalCount` counts errors and warnings available from the involved sources; `shownCount` and
`omittedCount` count entries selected for this delivery. Missing `resolvedCount` means unknown.
Optional `errorCount` and `warningCount` (P2-135) split `totalCount`, from the same counts the model
receives; status items omit them. Optional `delivery` is `inline` when the item came with the
file-change tool result and `late` when it arrived before a later model request; unknown values
decode as `unknown`. Items saved before P2-135 have none of the three.

Files carry `batchId/path/serverId/source/collectedAt?/documentVersion?/freshness/incomplete/reason?/diagnostics`.
`collectedAt` is Unix milliseconds; `freshness` is `current/versionUnconfirmed/deleted/stale`.
Pending/unavailable status records use batch ID 0 and omit collection time and document version.
Each diagnostic includes `severity/range/source?/code?/message`; ranges retain LSP zero-based
UTF-16 positions, and numeric diagnostic codes are represented as strings. Only errors and warnings
are delivered to the model; text rendering uses one-based positions and the approved English template
in DESIGN. Model delivery is bounded by 20 entries, 8 KiB per block and 1 KiB per entry.

Old snapshots default to an empty server list, and old clients skip the new item/event kinds.
No protocol version bump or changes to existing file-change payloads are required.

## Non-interactive turns (P2-30)

The `nonInteractiveInput` info feature advertises `nonInteractive` (default false)
and optional `approvalPolicy` in input requests. They apply only to the turn started
atomically by that input, which requires an idle session. The override never changes
saved session permissions. The former `nonInteractive` session setting is ignored
when reading old data and is no longer emitted. During this turn, further input is
rejected, approval requests are declined and user questions answered immediately. Existing
`request.opened/resolved` events identify these resolutions with
`clientName: "non-interactive"`; no client answer is required. Goals retain their
state and budget accounting, but goals and background notifications do not start
new turns automatically until the next ordinary input. Opening the session requires
no settings change, even while exec is running; clients can watch and interrupt it.

`canter exec` checks the feature before sending session requests, follows the
server's sandbox setting unless `--yolo` disables it for this opening, and exposes the JSONL result and exit-code contract
documented in `docs/DESIGN.md` under P2-30.

## Work 会话（P2-332，`workSessions`）

客户端看到 `/v1/info.features` 包含 `workSessions` 才提供 Work 入口。以下请求在用户选的文件夹中建立会话，该文件夹可以是普通目录。目录信任和沙箱沿用 Code 的规则。Work 创建请求省略 `approvalPolicy` 时使用 `autoReview`，显式指定时使用指定值。

```json
{"kind":"work","cwd":"/home/user/documents","model":"","clientName":"example"}
```

创建响应、快照和列表摘要均返回 `kind: "work"`，fork 继承种类和工作目录。终端用 `canter work` 在当前目录打开，远程用 `canter work --server <name> --cwd <absolute-path>`。状态栏显示 work，`/new` 延续 Work，`/resume` 只列 Work 会话。

Work 使用与 Code 相同的工具。系统提示要求新建产出文件，并在改动已有文件前列出数量和例子，通过 `ask_user` 等待同意。会话读取文件夹指令，跳过全局指令和所有钩子。`GET /v1/sessions/{id}/skills` 可以返回来源为 `bundled` 的 docx、xlsx、pptx。同名技能按所选文件夹、用户主目录、程序自带的顺序取第一份。

### Work 每轮的文件变更（P2-333）

顶层 Work 会话在轮末通过 `item.completed` 发送至多一个 `workspaceChanges`，位于 `turn.completed` 之前。例如，归档一张发票并生成报表后，客户端可以收到以下事件载荷。

```json
{"type":"item.completed","turnId":"t1","item":{"type":"workspaceChanges","id":"f1","created":["pdf/invoice.pdf","report.xlsx"],"modified":["notes.txt"],"deleted":["invoice.pdf"],"complete":true}}
```

`id` 是条目 ID。`created`、`modified`、`deleted` 各自按路径排序，路径相对于会话的 `cwd`。移动或改名在旧路径记删除、新路径记新建。服务端在轮首、轮末比较普通文件的大小和修改时间，因此清单也能反映命令和其他进程在这段时间造成的变化。遍历跳过 `.git` 目录、`.DS_Store` 和符号链接。

每次扫描最多检查 10,000 个目录项（文件和目录都占名额），限时 1 秒。`complete` 为 `true` 表示两次都扫全；此时三个列表都为空就省略整个条目。任一次达到上限而仍有未检查的内容时，`complete` 为 `false`，即使列表全空也会发送。缺失的一侧必须已查明，才会报告新建或删除。子目录读不了、某一项读不了或文件名不是 UTF-8 时，跳过那部分并把 `complete` 记为 `false`，其余变化照常列出；扫描途中被删掉的项直接跳过。只有会话的 `cwd` 本身读不了时才只发一条英文 `warning`，轮次照常结束。

条目随所属轮进入快照、重放、fork、回退和导出。写代码、聊天和子 agent 会话均跳过扫描。清单只供客户端使用，模型历史中没有这个条目。此扩展无需新能力名，旧客户端沿用 Item 的 Unknown 分支跳过，新客户端可以直接读取缺少此条目的旧会话。

## 聊天会话（P2-330，`chatSessions`）

客户端只在 `/v1/info.features` 包含 `chatSessions` 时提供聊天入口。`POST /v1/sessions` 省略 `kind` 或传 `"code"` 时必须提供 `cwd`，沿用写代码会话的行为。传 `"chat"` 时可以省略 `cwd`，服务端忽略传入的目录。未知种类返回 HTTP 400 `invalid_request`。例如下面的请求使用默认模型创建聊天：

```json
{"kind":"chat","model":"","approvalPolicy":"alwaysAsk","clientName":"example"}
```

创建响应及后续快照在 `session.kind` 返回种类，在 `session.settings.cwd` 返回实际目录。列表摘要带 `kind` 和 `cwd`。种类创建后固定，fork 继承种类。读取旧记录时缺省按 `code`，客户端收到不认识的种类也按 `code` 显示。客户端按种类区分聊天和写代码，聊天目录不参与项目分组、最近文件夹或按目录筛选聊天。

服务端给每个聊天一个受信任的空目录。默认位置与下节的 `uploads` 同级，名为 `chats/<会话 id>`。自定义状态目录使用同级的 `<CANTER_HOME>-chats/<会话 id>`。关闭、恢复和移入回收站保留目录，永久清理时一并删除聊天目录和上传目录。fork 的聊天拥有自己的空目录和上传范围。

聊天能使用 `web_search`（配置搜索提供方时）、`web_fetch`、`ask_user`，以及读取本次上传和全局记忆的 `read`。`write` 和 `edit` 仅允许写全局记忆。服务端限制工具与文件范围，所有时机均跳过钩子；聊天不加载全局或项目指令、技能及项目记忆。模型、思考强度、批准与压缩沿用普通会话的接口。

对已打开的聊天，`/v1/sessions/{id}/workspace` 各接口按实际工作目录处理。在默认的空目录中，合法请求返回如下：

| 方法与路径 | 结果 |
| --- | --- |
| `GET /summary` | 200，`branch` 和 `changedLines` 均为 null。请求 `untrackedLines=true` 时该值也是 null。 |
| `GET /status` | 200，`unavailable`，原因是 `not a git repository`。 |
| `GET /diff` | 400 `invalid_request`，无法取得仓库改动。 |
| `GET /review` | 审查本地改动返回 400 `invalid_request`。指定 PR 时仍交给服务端的 `gh`；能解析并读取该 PR 时返回 200 和审查输入，否则返回 400。 |
| `GET /entries` | 200 SSE，结束批次为 `{"entries":[],"truncated":false,"done":true}`。 |
| `GET /file` | 读取目录内不存在的文件返回 400 `invalid_request`、`file not found`。上传目录位于工作区外。 |
| `GET /search` | 有效查询返回 200，`matches` 为空，`truncated` 和 `incomplete` 均为 false。 |
| `POST /stage` | 400 `invalid_request`，没有工作树可暂存。 |
| `POST /unstage` | 400 `invalid_request`，没有工作树可取消暂存。 |
| `POST /discard` | 400 `invalid_request`，没有工作树可撤销改动。 |
| `POST /commit` | 400 `invalid_request`，没有仓库可提交。 |
| `POST /push` | 400 `invalid_request`，没有仓库可推送。 |
| `GET /upstream` | 400 `invalid_request`，无法查询当前分支。 |

## 读取会话图片（P2-337，`sessionImages`）

当 `/v1/info.features` 含 `sessionImages` 时，客户端可用 `GET /v1/sessions/{id}/images/{name}` 显示用户贴的图、`fileRead` 读到的图和 MCP 工具返回的截图。`id` 是存下副本的会话 ID，子 agent 的图片用子会话 ID。`name` 取自输入事件或工具项目 `contentItems` 中的 `localImage.path`，按单个 URL 路径段编码。服务端只读取该会话目录里以 `image-` 开头的普通文件副本。未打开的会话和已经搬走的只读会话也能取图。

成功返回 HTTP 200，响应体是副本的原始字节。`Content-Type` 按内容识别为 `image/jpeg`、`image/png`、`image/gif` 或 `image/webp`。`Content-Length` 是实际字节数。`Cache-Control: private, max-age=31536000, immutable` 允许客户端私有缓存这个副本。

本机 Unix socket 沿用文件权限鉴权，远程 TCP 请求须携带有效 Bearer 令牌。错误体为 `{code, message}`。

| HTTP | `code` | 原因 |
| --- | --- | --- |
| 400 | `invalid_request` | ID 或文件名不合规、图片是符号链接或其他非普通文件、副本超过单图 8 MiB 上限，或无法识别图片格式。 |
| 401 | `unauthorized` | TCP 请求缺少有效令牌。 |
| 404 | `session_not_found` | 找不到会话目录。 |
| 404 | `invalid_request` | 指定会话里找不到该图片副本，消息为 `image not found`。 |
| 500 | `internal` | 文件系统读取失败。 |

## 往会话里传文件（P2-322，`sessionFiles`）

当 `/v1/info.features` 含 `sessionFiles` 时，客户端可调用 `POST /v1/sessions/{id}/files?name=<原文件名>`。请求体直接放文件字节，任意类型和空文件都可上传。接口沿用本机 Unix socket 和远程 TCP Bearer 认证，会话须已打开。

按 URL 查询参数编码 `name`。服务端按 `application/x-www-form-urlencoded` 解码，`+` 会变成空格，文件名里的 `+` 要编成 `%2B`（Swift 的 `URLComponents.queryItems` 默认不转义 `+`）。解码后必须是单独一个非空文件名，最多 255 个 UTF-8 字节，不能是 `.`、`..`，也不能含 `/`、NUL 或控制字符。服务端保留原名。成功返回 HTTP 200 和 `SessionFile`，例如：

```json
{"path":"/srv/canter-uploads/s-123/44959b0e-8996-4040-9928-cbf863ad6593/notes.pdf","name":"notes.pdf","sizeBytes":5824}
```

`path` 是服务器上的绝对路径，`sizeBytes` 是实际收到的字节数。客户端可在后续输入里引用这个路径，agent 用现有的 `read`、技能或命令处理文件；开启沙箱时也能直接读取。上传本身不会发起模型请求、追加事件或修改工作区。

上传根目录由服务端启动时的进程环境决定：

- `CANTER_HOME` 未设或等于 `$HOME/.canter` 时，macOS 用 `~/Library/Application Support/canter/uploads`。
- 同样条件下，Linux 用 `$XDG_DATA_HOME/canter/uploads`。`XDG_DATA_HOME` 未设或不是绝对路径时，用 `~/.local/share/canter/uploads`。
- 其他 `CANTER_HOME` 用同级的 `<CANTER_HOME>-uploads`，例如 `/srv/canter` 对应 `/srv/canter-uploads`。

每次上传独占 `<上传根目录>/<会话 id>/<新子目录>/<原文件名>`，同名文件各有路径。上传目录权限为 0700，文件为 0600。服务端流式写入隐藏临时文件，收全并同步后才发布正式文件。客户端断开、连续 60 秒未收到数据、超限或写盘失败，都会清掉本次临时文件和子目录。只要持续传输，整次上传没有时长上限。

关闭会话或移入回收站会保留原路径，手动恢复会话后仍可读取。每次自动清理在处理会话保留期后，删除上传根目录下会话 ID 合法、且在 `sessions/` 和 `trash/` 都已不存在的目录，包括本次到期删除的会话和此前留下的孤儿目录。

| HTTP | `code` | 原因 |
| --- | --- | --- |
| 400 | `invalid_request` | 缺少文件名、文件名无效或请求体不完整。 |
| 401 | `unauthorized` | TCP 请求缺少有效令牌。 |
| 404 / 409 | `session_not_found` / `session_not_resumed` | 会话不存在，或已存盘但尚未打开。 |
| 408 | `invalid_request` | 连续 60 秒没有收到文件数据。 |
| 413 | `invalid_request` | `Content-Length` 超过上限时立即拒绝；实际收到的字节超过上限也立即停止，英文消息给出字节上限。 |
| 500 | `internal` | 无法创建目录、写入、同步或发布文件。 |

## 会话工作区只读查询（P2-299）

`/v1/info.features` 的 `workspaceQueries` 表示支持 summary、diff、status、review 和 entries。协议版本仍为 1，旧客户端可继续使用原有接口；新终端本机和远程都调用这些接口，缺能力时提示 `canter serve --replace`（远程沿用在服务端机器升级的提示），不回退客户端 git 或目录遍历。

工作区根目录和环境来自已打开会话，不接受客户端指定执行命令、cwd 或 env。未打开的存盘会话返回 `session_not_resumed`，不存在的会话返回 `session_not_found`。查询不发模型请求、不产生会话事件，也不修改工作区；HTTP、TCP 认证和现有错误体约定不变。

| 方法与路径（前缀 `/v1/sessions/{id}/workspace`） | 返回 |
| --- | --- |
| `GET /summary` | `WorkspaceSummary`：`branch`（分支或 detached HEAD 的 7 位提交名）、`changedLines`（`[added, removed]` 或 null）。`changedLines=false` 跳过已跟踪文件的计数，此时该字段为 null，调用方保留已有计数。可选 `untrackedLines=true` 另取新文件总行数。 |
| `GET /diff` | `WorkspaceDiff`：仓库 `root`、`staged`、`unstaged`、`untracked`；后三项各为 `{text, truncated}`。不可用时按原来的 git 错误返回 `invalidRequest`。 |
| `GET /status` | `WorkspaceStatus`：`{type:"repository", branch, entries:[[XY, path], ...]}`，或 `{type:"unavailable", reason}`。会话 cwd 内的路径相对 cwd 显示，首段字面名为 `~` 时写成 `./~` 或 `./~/…`。会话 HOME 下、cwd 外的路径显示为 `~/…`。Git 写接口原样接受这些路径。 |
| `GET /review?target=...&clientName=...` | 原样组装的 `SessionInputParams`。`target` 缺省/空字符串为未提交改动，否则为 PR 编号或 GitHub PR HTTPS URL；`clientName` 必填。只准备输入，不开始审查；客户端仍通过原有 `/input` 提交，仍要求 `review` 能力。 |
| `GET /entries` | 一次遍历的 SSE 流，每个 `data` 为 `WorkspaceEntriesBatch`（见下）。 |
| `GET /file?path=...&startLine=...&endLine=...` | `workspaceFile` 能力。返回单个普通文件的 `WorkspaceFile`，行范围可省略。 |
| `GET /download?path=...` | `workspaceDownload` 能力。返回单个普通文件的完整原始字节。 |
| `GET /search?q=...&caseSensitive=...` | `workspaceSearch` 能力。按文字搜索文件内容，一次返回 JSON 格式的 `WorkspaceSearch`。 |

`workspaceSearch`（P2-321）去掉 `q` 的首尾空白，按字面子串逐行匹配。默认使用 Unicode 简单大小写折叠，传 `caseSensitive=true` 可精确区分大小写。以 LF 分行，去掉行尾的 CR，非 UTF-8 字节按替换字符解码。空白查询返回 HTTP 400、`invalid_request`、`query must not be empty`。

先搜 cwd，再按顺序搜 `additionalDirectories`。每个根沿用 `/entries` 的会话环境、忽略规则和按文件名排序的遍历顺序，包括隐藏文件，跳过符号链接及 `.git`、`.hg`、`.svn`、`.jj`。搜索没有条目枚举上限。服务端按 `/file` 的范围和受保护路径规则逐个打开普通文件。受保护、不可读、大于 8 MiB 或前 8000 字节含 NUL 的文件均跳过。

响应为 `{query, matches, truncated, incomplete}`。`query` 是去掉首尾空白的查询。每个命中行返回一条 `{path, line, text, ranges, clippedBefore, clippedAfter}`，同一文件内按行号递增。`path` 在 cwd 内为相对路径，加进来的目录内为绝对路径，可原样交给 `/file`。`line` 从 1 起。`text` 最多 300 个 Unicode 标量，长行的窗口从首个命中前最多 100 个标量处开始。`clippedBefore` 和 `clippedAfter` 表示对应一侧还有原文。`ranges` 按从左到右的顺序列出完整落在窗口内的非重叠命中。每个 `[start, end]` 都是相对返回文本的 UTF-16 码元偏移，左闭右开。

发现第 501 个命中行时返回前 500 行，`truncated` 为 true。枚举和读取共用 5 秒，截止时返回已有结果，`incomplete` 为 true。两个标记独立判断。客户端断开即取消搜索。整次请求超过 8 秒时返回 HTTP 500、`internal`、`searching workspace timed out`。认证和会话错误沿用本组约定。

`workspaceFile`（P2-314）接受相对会话 cwd 的路径或绝对路径，沿用 `/entries` 和工具记录的写法，不展开 `~`。文件和工作区目录都解析符号链接，文件必须位于 cwd 或某个 `additionalDirectories` 内。沿用会话 `read` 工具的受保护路径，canter 状态目录即使位于工作区内也拒绝。响应的 `path` 是去掉 `.`、`..` 的绝对路径，保留请求里的符号链接名。

`startLine`、`endLine` 从 1 开始，两端都包含，默认从第 1 行读到文件尾。`text` 保留换行，非 UTF-8 用替换字符。响应的 `startLine` 是起始行，`endLine` 是实际返回的最后一行。空文件或起始行超出文件末尾时，`text` 为 `""`，`endLine` 为 null。`totalBytes` 给出整个文件的字节数，`totalLines` 统计整个文件的行数，包含末尾没有换行的最后一行。大于 64 MiB 时 `totalLines` 为 null。

返回的 `text` 最多 1 MiB，按整行截断；选区首行单独就超限时，在 UTF-8 字符边界截断该行。仅因大小上限省略了选区内容时 `truncated` 为 true。文件前 8000 字节内有 NUL 时，返回 `binary: true`、`text: null`、`totalLines: null`、`startLine: 1`、`endLine: null`、`truncated: false`，忽略行范围。

| HTTP | `code` | `message` 与条件 |
| --- | --- | --- |
| 400 | `invalid_request` | `path is required`（缺少或为空）、`outside the workspace`（越界）、`protected path`（受保护）。 |
| 400 | `invalid_request` | `file not found`（不存在）、`not a file`（目录、设备、FIFO 等）、`permission denied`（文件系统拒绝访问）。 |
| 400 | `invalid_request` | `invalid line range`（行号无效，或结束行小于起始行）。 |
| 404 / 409 | `session_not_found` / `session_not_resumed` | 沿用工作区查询的会话错误。 |
| 500 | `internal` | 整次查询超过 5 秒时为 `reading file timed out`，其他读取失败返回通用错误。 |

`workspaceDownload`（P2-331）适用于已打开的 coding 和聊天会话。客户端在 `/v1/info.features` 包含 `workspaceDownload` 时显示下载。请求为 `GET /v1/sessions/{id}/workspace/download?path=...`，必填的 `path` 是相对会话 cwd 或绝对的文件路径。用查询参数编码传文件名（字面的 `+` 编为 `%2B`）。目录范围、符号链接解析和受保护路径规则与 `/file` 相同。

成功返回 HTTP 200，响应体是原始字节。`Content-Length` 是实际返回的文件字节数，空文件为 0。`Content-Type` 按请求文件名的扩展名确定，未知类型用 `application/octet-stream`。

`Content-Disposition: attachment` 的 `filename` 给出 ASCII 文件名或兼容名。原名含非 ASCII 字符或需要转义时，额外给出 `filename*=UTF-8''...`，客户端应优先使用该值。例如 `报表.xlsx` 对应 `filename*=UTF-8''%E6%8A%A5%E8%A1%A8.xlsx`。[RFC 6266 §4.3](https://www.rfc-editor.org/rfc/rfc6266#section-4.3)、[RFC 5987 §3.2.1](https://www.rfc-editor.org/rfc/rfc5987#section-3.2.1)

超过 `limits.downloadMaxBytes` 时，服务端在发送文件内容前返回 HTTP 413、`invalid_request` 和 `file exceeds the download limit of 104857600 bytes`。路径错误沿用上表的 HTTP 400 和对应消息。TCP 请求缺少有效 Bearer 令牌返回 401 `unauthorized`，会话不存在返回 404 `session_not_found`，尚未重新打开返回 409 `session_not_resumed`，其他读取失败返回 500 `internal`。

分支、改动数、diff、review 和 status 只查询 cwd 所在的仓库，支持 git worktree。git 仍清空继承环境，仅从会话环境取 PATH，保留原来的配置、hooks、fsmonitor、filter、external diff/textconv 等加固；改动数/status 的 2 秒以及 diff/review 的 15 秒超时不变。PR 准备的 `gh` 在服务端运行，使用会话环境及该环境中的登录，原有 `GIT_*`、`GH_DEBUG` 清理不变；没有安装或没有登录时返回原错误，不尝试客户端登录。review 文本、数据分隔、统计和截断预算不变。

`/v1/info.features` 中的 `untrackedDiff` 表示同时支持以下两个查询参数。省略参数或传 `false` 时，响应省略对应的新字段。

- `GET /diff?untrackedContent=true` 增加 `untrackedDiff: {text, truncated}` 和 `untrackedFiles: [{path, lines, binary}]`。`path` 是相对仓库根的文件名，Git 对特殊字符的引号和转义会还原。逐文件记录按同一响应中 `untracked.text` 的完整路径行排列。服务端列表的上限是 256 KiB（`LIMIT`），`untracked.truncated` 为 true 表示 `untrackedFiles` 也不全。32 KiB（`LIST_LIMIT`）是终端和 `/review` 展示列表时各自采用的上限。
- 新文件按从 `/dev/null` 整份新增的格式显示，省略 `index` 行。单行的块头写 `@@ -0,0 +1 @@`，多行写 `@@ -0,0 +1,N @@`。空文件只有文件头，末行缺换行会带 Git 标记，非 UTF-8 内容用替换字符显示。符号链接的内容是链接目标路径。前 8000 字节内含 NUL 的文件只显示文件头和二进制提示，记录为 `binary: true, lines: 0`。
- `untrackedDiff.truncated` 只在新文件 diff 文本超出 256 KiB 或计数超出每次请求的 8 MiB 读取预算时为 true。遇到读不了的项（如 Git 列出的嵌套仓库 `nested/`），diff 跳过该项，继续输出后面的文件。该项仍列在 `untrackedFiles` 中，`lines` 为 null，`binary` 为 false。遇到剩余预算不足以数完的文件时，其 `lines` 为 null，diff 在已有内容及该文件的 `diff --git`、`new file mode` 两行后截断，仍受 256 KiB 上限约束。逐文件记录继续返回。读取内容和计数都计入整个 diff 请求原有的 15 秒，超时返回 `collecting changes timed out`。
- `GET /summary?untrackedLines=true` 增加 `untrackedLines`。完整计数时返回整数，无新文件时为 0。计数超出 8 MiB 预算、列表截断、文件读取或 Git 失败、计数超过 2 秒时返回 null。该参数可与 `changedLines=false` 合用。

`/entries` 的响应为 `text/event-stream`，每批最多 256 项：

```json
{"entries":[{"label":"src/","dir":true},{"label":"src/main.rs","dir":false}],"truncated":false,"done":false}
```

先遍历 cwd（相对路径），再按顺序遍历 `additionalDirectories`（绝对路径）；目录 label 以 `/` 结尾。每个目录分别最多 10,000 项，合计可超过 10,000，某个目录超限后仍继续下一个目录；这是保留原有候选及超限表现的明确约定。忽略规则、名字顺序、不跟随符号链接、跳过版本控制目录及不能输入的名字均与原终端遍历一致。`truncated` 累计表示至少一个目录超限；最后一批 `done:true`，可以没有 entries。失败的结束批次带可选 `error`；流在 `done:true` 之前断开应视为失败，不把残缺结果当完整列表。不提供游标或重放；一次请求只遍历一次，关闭响应取消遍历。客户端保留原来的过滤和排序算法。

为了让 `ignore` 库的进程级 HOME/XDG/git 配置发现严格使用会话环境，服务端以内部 worker 运行原遍历代码，并流式转发结果；不会修改常驻服务端的进程环境。原有文件路径输入等协议不变。本组是 canter 的窄查询扩展，和 Codex 的 `fuzzyFileSearch`、`gitDiffToRemote`、`review/start` 不同：canter 在客户端筛选文件，在当前会话提交普通审查输入。P2-314 起还可以只读会话工作区（cwd 和加进来的目录）里的单个文件，沿用 `read` 工具的工作区范围和受保护路径约束。本组只读查询不改工作区。客户端点选的 Git 写操作见下一节。协议仍不提供写文件和通用命令执行接口。

## 会话工作区 git 写操作（P2-316）

`/v1/info.features` 中的 `workspaceGit` 表示支持以下六个接口，协议版本为 1。前缀为 `/v1/sessions/{id}/workspace`。本机和远程沿用会话工作区的认证与会话查找规则。调用不发模型请求，不写会话事件，不进入模型上下文。

`workspaceDiscardExpect` 表示 `POST /discard` 支持 `expect`，且 `GET /status` 将会话 cwd 下字面名为 `~` 的子目录写成 `./~/…`。旧版服务端只有 `workspaceGit`、没有这项能力时，撤销请求体的 `deny_unknown_fields` 会拒绝带 `expect` 的请求，返回 400 `invalid_request`，整批撤销都不会执行。

| 方法与路径 | JSON 请求体 | 成功响应 |
| --- | --- | --- |
| `POST /stage` | `{"paths":["file"]}` 或 `{"all":true}` | `{}` |
| `POST /unstage` | 同上 | `{}` |
| `POST /discard` | `{"paths":["file"]}`，可选 `"expect":[" M"]` | `{trashed:[{path,location}]}`，只列实际回收的项目 |
| `POST /commit` | `{"message":"说明"}` | `{commit,summary}`，完整提交 SHA 和最终提交说明的第一行 |
| `POST /push` | `{}` 或 `{"setUpstream":true}`，默认 false | `{output}` |
| `GET /upstream` | 无 | `{branch,upstream,ahead,behind,remotes,remoteUrls:[{name,url}]}` |

`paths` 是非空数组，接受 `GET /status` 的路径写法。相对路径从会话 cwd 算起，`~/` 从会话 HOME 算起，也可传绝对路径。解析符号链接后须在 cwd 所属工作树内，支持 linked worktree。文件名按字面值传给 Git，空格、通配符和开头的短横线都可直接使用。暂存与取消暂存按整个文件操作。`paths` 和 `all:true` 必须恰好给一个，后者选择整个工作树。

`POST /discard` 的 `expect` 与 `paths` 按下标一一对应。每项原样传入 `GET /status` 的两个状态字符，包括空格，如 `"??"`、`" M"`、`"A "`。同一路径有两行时，传任一行的状态即可。数组长度不同或状态长度不为两个字符时返回 400 `invalid_request`。省略 `expect` 时直接按当前状态撤销。

提供 `expect` 时，服务端取得工作树写锁后逐项核对。首个状态不符的路径（包括已干净、没有状态条目的路径）会使整批撤销取消，返回 409 `conflict` 和 `reason: "changed"`，英文 `message` 给出该路径及其全部当前状态。核对与实际撤销之间仍有短暂空档，agent 或其他未持有 canter 写锁的进程仍可能改动文件。

| 撤销时的状态 | 处理 |
| --- | --- |
| 已跟踪的修改、删除，或暂存与工作区各有修改 | 暂存区和工作树一起恢复到 HEAD。对于 Git 识别的改名，选中任一端都会恢复两端。若目标端仍在工作树中，先将它连同未暂存的修改移入回收处。若目标端的工作副本已删除（`AD`），先保存仅存的暂存副本。两种情况都在 `trashed` 中返回回收位置。 |
| 新加进暂存区的文件，包括 `A`、`AM`、intent-to-add | 从暂存区拿掉，将工作树中现存的内容放进回收处。对于工作副本已删除的暂存新增文件（`AD`），先把暂存区里仅存的副本存入同一回收处。 |
| 未跟踪的 `??` 文件或目录 | 整项移到服务端 `<CANTER_HOME>/workspace-trash/<毫秒时间>-<UUID>/<仓库内相对路径>`，跨文件系统时先复制成功再移除源项。`path` 沿用 status 的显示规则，`location` 是找回该项的绝对路径。回收处不自动清理。同批后续文件移动或 Git 命令失败时，错误说明给出已创建的回收目录。 |
| 冲突、越界或受保护的路径 | 操作前检查所选路径。冲突返回 `unmerged path`，越界返回 `outside the repository`，沿用 `workspaceFile` 的受保护路径，返回 `protected path`。 |

提交说明去掉首尾空白后须非空。只提交当前暂存区，使用用户的 Git 配置，执行正常的提交钩子，不 amend。

已有上游时，Git 选定的推送远程必须与上游远程同名，上游引用也必须是 `refs/heads/<当前分支>`。两项都满足才向该远程推送当前同名分支，不强推。去向不一致时返回 400 `invalid_request`，省略 `reason`，提示从终端推送。`push.default=upstream` 也适用上述检查。没有上游时，只有显式给 `setUpstream:true` 才会向已配置的 `origin` 推送同名分支并设置跟踪关系。detached HEAD 或缺少所需的远程时失败。

上游查询沿用只读 Git 的环境加固，只读本机的仓库配置和跟踪引用，不联网、不 fetch。`remotes` 只含远程名。detached HEAD 时 `branch` 为 null，没有上游时 `upstream`、`ahead` 和 `behind` 均为 null。已配置的上游引用在本机缺失时仍给出上游名，两个计数为 null。

`/v1/info.features` 含 `workspaceRemoteUrls` 时，`remoteUrls` 按 `remotes` 的顺序给出每个远程的名称和 fetch 地址。地址取自 `git remote get-url <名字>`，包含仓库配置中 `insteadOf` 的改写结果。某个地址取不到时，只有该项的 `url` 为 null。没有远程时数组为空。

本地路径和 `file://` 地址原样返回。其他以 `scheme://` 开头的地址去掉整个 userinfo，即从 `://` 后到主机名前最后一个 `@` 为止的部分。例如 `https://user:token@host/o/r.git` 返回 `https://host/o/r.git`，`ssh://git@host/x` 返回 `ssh://host/x`。scp 写法 `git@host:path` 保留 `git@`。`<transport>::<地址>` 保留 `<transport>::` 前缀，对其后的地址应用同一规则。

写操作由用户在客户端点选，使用服务端会话的完整环境，可用已有的凭证助手、SSH agent、Git 配置和钩子。工作树或 index 被环境重定向到别处时拒绝操作。子进程使用空 stdin 和独立的 Unix 会话，设置 `GIT_TERMINAL_PROMPT=0` 并关闭交互式凭证提示。写操作不经过 agent 沙箱或批准。同一物理工作树一次只接受一个写操作，其他写请求立即返回 409。暂存、取消暂存、撤销整次限时 60 秒，提交和推送为 5 分钟，上游查询为 5 秒。超时或客户端断开会终止正在运行的进程组，包括其中的钩子和传输子进程。

错误保留 `{code,message}`，这组六个接口另可返回 `reason`、`output`。Git 命令失败时带原始输出，`output` 合并标准输出、标准错误，保留末尾最多 32 KiB 的原始字节，非 UTF-8 用替换字符。推送成功时的输出使用同一上限。需要解析的 Git 数据单次最多 8 MiB；例如撤销时若状态列表超限，会先返回错误，避免按不完整的列表操作。

| HTTP | `code` | `reason` | 条件 |
| --- | --- | --- | --- |
| 409 | `conflict` | `busy` | canter 正在写同一工作树 |
| 409 | `conflict` | `locked` | Git 的 index 或引用锁被占用 |
| 409 | `conflict` | `changed` | 撤销时路径的当前状态与 `expect` 不符 |
| 409 | `conflict` | `pushRejected` | 远程有本地没有的提交 |
| 400 | `invalid_request` | `noUpstream` | 没有上游，且未请求设置上游 |
| 400 | `invalid_request` | `nothingStaged` | 没有暂存的改动可提交 |
| 500 | `internal` | `timedOut` | 超过整次调用的时限 |
| 400 | `invalid_request` | 省略 | 参数、路径、冲突文件、非 Git 工作树或其他 Git 错误 |
| 404 / 409 | `session_not_found` / `session_not_resumed` | 省略 | 会话不存在或须先 resume |

## git 分支和 worktree（P2-317）

`GET /v1/info` 的 `features` 含 `gitWorktrees` 时，新会话页可用下列接口。调用沿用本机 socket 和远程令牌认证，无需会话 ID。`path` 必填，建 worktree 的 `location` 可省略。两者都接受绝对路径、`~` 或 `~/…`，后两种按 `/v1/info.home` 展开。

| 方法与路径 | 参数 | 成功响应 |
| --- | --- | --- |
| `GET /v1/git/branches?path=…` | 仓库内的目录 | `{repository,current,base,branches:[{name,upstream,worktree}],truncated}` |
| `GET /v1/git/worktrees?path=…` | 仓库内的目录 | `{repository,worktrees:[{path,branch,head,main,locked,prunable,dirty}]}` |
| `POST /v1/git/worktrees` | `{path,branch,create?,base?,location?}` | `{path,branch}`，绝对路径可直接用作新会话的 cwd |
| `POST /v1/git/worktrees/remove` | `{path,deleteBranch?}`，path 指向待删 worktree 的根目录 | `{path,branch,branchDeleted,branchOutput}` |

`repository` 是主 worktree 的根目录。`current` 是所问目录检出的分支，detached 时为 null。`base` 来自本机的 `refs/remotes/origin/HEAD`（如 `origin/main`），缺失时为 null。有同名标签时 Git 会给出可区分的名字，如 `remotes/origin/main`。分支列表只含本地分支，按最近提交时间降序，超过 1000 个时只回前 1000 个并标记 `truncated`。`upstream` 是上游短名，`worktree` 是检出该分支的目录，各自缺失时为 null。查询只读本机引用，不 fetch。

worktree 列表的 `head` 是提交号前 7 位，unborn 时为 null。`branch` 在 detached 时为 null。`main` 表示主 worktree，`locked` 和 `prunable` 对应 Git 的标记。`dirty` 表示有暂存、未暂存的改动或未忽略的新文件。目录已丢失、状态不可读或探查超时，该项回 null，其他项照常返回。

建 worktree 时，`create` 默认 true，从 `base` 建一个新分支。省略 `base` 使用所问目录所在 worktree 的 HEAD。Git 使用 `worktree add --no-track -b`，所以从 `origin/main` 起步的新分支也没有上游，rein 可用 P2-316 的 `setUpstream:true` 发布到同名远程分支。`create:false` 检出一个已有且空闲的本地分支，此时传 `base` 会返回 400。分支名按 `git check-ref-format --branch` 校验。默认位置为主仓库的同级目录 `<主仓库目录名>-worktrees/<分支名，/ 换成 ->`。指定或默认位置已存在时均拒绝，包括空目录。

删除前，服务端检查主 worktree、Git 的 locked 标记、未提交改动和打开会话的占用。会话的 cwd 或任一 additionalDirectories 位于该 worktree（含子目录）时返回 `inUse`。只存盘、当前未打开的会话不挡删除。删除只用 `git worktree remove`。`deleteBranch` 默认 false。为 true 且原来检出了分支时，成功删除 worktree 后再运行 `git branch -d`。例如分支尚未合并，worktree 已删除，分支保留，响应中 `branchDeleted:false`、`branchOutput` 为 Git 的原始输出。其他情况下 `branchOutput` 为 null。detached worktree 的 `branch` 为 null，`branchDeleted` 为 false。被忽略的文件（如 `.env`、构建产物）随 worktree 一起删除。`dirty` 列表用只读加固、不读用户全局配置；删除前的检查用完整配置，所以只被全局 ignore 忽略的文件在列表里算 dirty，删除时却放行并删掉。detached worktree 上只在其 HEAD 上、不在任何分支或标签上的提交，删除后不再有引用（`git worktree remove` 本身也不挡），只能在 gc 前用 `git fsck` 找回。

两项 GET 使用现有只读 Git 加固，各限时 5 秒。检查 dirty 时，每个 worktree 最多用 1 秒，并受整次查询的剩余时间约束。写操作采用服务端给未传 env 的新会话使用的完整环境，沿用 P2-316 的 Git 配置、钩子、空 stdin、独立进程组和非交互凭证设置。按物理 git common dir 串行建删，同仓库的另一项建删立即返回 `busy`。建限时 5 分钟，删（含删分支）限时 60 秒，超时或客户端断开会终止运行中的进程组。建 worktree 在检出途中被终止时，可能留下 Git 标记为 locked（`initializing`）、只检出一半的 worktree 和已建好的分支，之后经本组接口删除回 `worktreeLocked`、同名重建回 `branchExists`；需在终端 `git worktree unlock`、`git worktree remove --force` 并视情况删除分支。canter 不另外执行 setup 脚本。调用不发模型请求、不产生会话事件、不进模型上下文、不走批准。

会话开在 linked worktree 里，启用沙箱也可以直接 `git commit`。macOS 和 Linux 的现有沙箱都放行该 worktree 的 gitdir 和主仓库的 common dir，继续保护 `config`、`hooks` 等路径。已有回归测试见 `crates/canter-tools/tests/sandbox.rs`。

错误使用 `WorkspaceGitError`。Git 命令失败时 `output` 保留标准输出和标准错误末尾最多 32 KiB，同 P2-316。

| HTTP | `code` | `reason` | 条件 |
| --- | --- | --- | --- |
| 400 | `invalid_request` | `notGitRepository` | 所问目录不在 Git 仓库里，message 为 `not a git repository` |
| 400 | `invalid_request` | `branchNotFound` | 检出已有本地分支时找不到该分支 |
| 400 | `invalid_request` | 省略 | 路径写法错误（`path must be absolute`）、非法分支名、无效 base 或其他 Git 错误 |
| 409 | `conflict` | `branchExists` / `branchInUse` | 要新建的分支已存在 / 要检出的分支已被占用 |
| 409 | `conflict` | `locationExists` | 目标位置已存在 |
| 409 | `conflict` | `mainWorktree` / `worktreeLocked` | 要删除的是主 worktree / Git 标记为 locked 的 worktree |
| 409 | `conflict` | `dirty` / `inUse` | 要删除的 worktree 有改动或新文件 / 有打开的会话在使用 |
| 409 | `conflict` | `busy` / `locked` | canter 正在同仓库建删 / Git 的锁已被占用 |
| 500 | `internal` | `timedOut` | 操作超出时限 |

## 列目录（P2-312）

`GET /v1/info` 的 `features` 含 `directoryListing` 时，客户端可在创建会话前调用 `GET /v1/directories?path=<路径>` 逐层选择工作目录。接口沿用服务端已有认证，查询只读，无需会话 ID。

`path` 省略、为空字符串或等于 `~` 时，列出 `/v1/info.home`。以 `~/` 开头的路径按此 HOME 展开，其余路径必须是绝对路径。服务端仅做字面展开并去掉末尾多余的 `/`，根目录保留为 `/`。例如，若 HOME 是 `/home/dev`，请求 `?path=~/projects/` 的响应可以是：

```json
{"path":"/home/dev/projects","entries":[{"name":"demo","path":"/home/dev/projects/demo"}],"truncated":false}
```

`path` 是本次列出的目录；每项的 `name` 是直接子目录名，`path` 是在顶层路径后拼上该名字的完整路径，可直接用于下一次查询。隐藏目录照列，由客户端选择是否显示。指向目录的符号链接保留链接自身的路径。文件、指向文件的链接、断链、无法读取元数据的项和非 UTF-8 名字均跳过。按名字的 UTF-8 字节序升序返回前 1000 项，仅在合格项超过 1000 时 `truncated` 为 true。

目录读取在阻塞线程执行，整次查询限时 5 秒。错误响应沿用 `{code, message}`：

| 情况 | HTTP | code | message |
| --- | --- | --- | --- |
| 相对路径或 `~user` | 400 | `invalid_request` | `path must be absolute` |
| 目录不存在 | 400 | `invalid_request` | `directory not found` |
| 路径不是目录 | 400 | `invalid_request` | `not a directory` |
| 没有读取权限 | 400 | `invalid_request` | `permission denied` |
| 查询超时 | 500 | `internal` | `listing directory timed out` |
| 其他读取失败 | 500 | `internal` | `server operation failed` |

### 目录详情（P2-313，`directoryDetails`）

`GET /v1/directories` 在顶层和每个子目录项都返回 `git`。客户端只需确认所选目录的 git 信息时可传 `entries=false`。服务端检查路径是目录，读取其 git 信息，跳过子项枚举，返回 `entries: []` 和 `truncated: false`。省略 `entries` 等同于 `entries=true`。

```json
{"path":"/home/dev/projects","git":null,"entries":[{"name":"demo","path":"/home/dev/projects/demo","git":{"kind":"repository","branch":"main"},"readable":true,"symlink":false,"hasSubdirectories":false}],"truncated":false}
```

- `git` 只看这个目录自己的 `.git`，仓库内的普通子目录返回 `null`。`.git` 是目录时，`kind` 为 `repository`。若它是含 `gitdir: <路径>` 的文件，相对路径从当前目录算起。目标 gitdir 内有 `commondir` 文件时为 `worktree`，否则为 `submodule`。无法识别或读取的指针返回 `git: null`。
- `branch` 取自 gitdir 的 `HEAD`。本地分支去掉 `refs/heads/`，detached HEAD 返回提交名的前 7 位。`HEAD` 读不了或无法识别时保留 `kind`，返回 `branch: null`。服务端直接读 git 元数据，无需启动 git 进程。`.git` 指针和 `HEAD` 只读取不超过 64 KiB 的普通文件，超限按读取失败处理。
- `readable` 表示能否打开该目录列举内容。`symlink` 表示这一项本身是指向目录的符号链接。链接保留自己的名字和路径，其余详情取自目标目录。
- `hasSubdirectories` 表示是否至少有一个非隐藏子目录，指向目录的符号链接也算。以 `.` 开头的项（含 `.git`）在这项判断中跳过。每个目录最多检查 1000 项，找到一个即返回 `true`，查完整个目录仍未找到才返回 `false`。读不了、查到上限仍有剩余项，或本次请求的 2 秒探查预算已用尽时返回 `null`。

### 在 HOME 下找目录（P2-313，`directorySearch`）

`GET /v1/directories/search?q=<字>` 从服务端的 `/v1/info.home` 向下搜索。只按目录名做不分大小写的子串匹配。`q` 去掉首尾空白后为空时返回 HTTP 400、`invalid_request`、`query must not be empty`。

HOME 的直接子目录为第 1 层，最多找 5 层。隐藏目录、`node_modules`、`target`、`__pycache__` 和第 1 层的 `Library` 整棵跳过。指向目录的符号链接、带有 `.git` 目录或文件的仓库均可命中，搜索到此为止。

响应为 `{query, entries, truncated, incomplete}`，`query` 是去掉首尾空白的查询，每项字段同目录详情。仓库在前，同组内先按层数从浅到深，再按完整路径的 UTF-8 字节序排列。命中超过 50 项时仅回前 50 项，并设 `truncated: true`。搜索 3 秒截止，超时返回已找到的结果并设 `incomplete: true`。截止后不再探查命中项的子目录，`hasSubdirectories` 可为 `null`。两个标记分别判断。文件系统操作在阻塞线程执行，整个请求最多等待 5 秒，超过时返回 HTTP 500、`internal`、`searching directories timed out`。

### 新建一层空目录（P2-313，`directoryCreate`）

`POST /v1/directories` 接受 JSON `{"path":"~/projects/demo"}`，在已有父目录下新建最后一层空目录，权限受服务端进程的 umask 控制。成功返回 HTTP 200 和展开后的完整路径，例如 `{"path":"/home/dev/projects/demo"}`。

`path` 必填且不能为空。绝对路径、`~`、`~/` 和末尾的 `/` 按列目录规则处理，保留符号链接路径。任一段为 `.` 或 `..` 时直接拒绝。错误响应沿用 `{code, message}`。

| 情况 | HTTP | code | message |
| --- | --- | --- | --- |
| 相对路径、`~user` 或空字符串 | 400 | `invalid_request` | `path must be absolute` |
| 有 `.` 或 `..` 段、含 NUL、名字过长 | 400 | `invalid_request` | `invalid directory name` |
| 父目录不存在 | 400 | `invalid_request` | `parent directory not found` |
| 父路径不是目录 | 400 | `invalid_request` | `not a directory` |
| 同名目录或文件已存在 | 409 | `conflict` | `already exists` |
| 没有权限 | 400 | `invalid_request` | `permission denied` |
| 创建超时（5 秒） | 500 | `internal` | `creating directory timed out` |
| 其他创建失败 | 500 | `internal` | `server operation failed` |

### 自动审查（P2-323，`autoReview`）

`/v1/info.features` 增加 `"autoReview"`，`PermissionMode`（`approvalPolicy`）增加 `"autoReview"`。协议版本不变，新建会话默认档位仍为 `alwaysAsk`。

- **底子同 `askForExecution`**：凡是 `askForExecution` 下直接放行（如工作目录及追加目录内的文件编辑、沙箱开启时的普通 shell 命令、只读 shell、允许规则和本会话已放行的调用）或直接禁止（`forbidden`）的，在 `autoReview` 下行为完全相同；区别只在「本来要弹批准框」的时刻。
- **哪些交给审查**：`askForExecution` 下本来要问的以下四类（且尚未点过「本会话都允许」）：
  - 普通 shell 命令（不在只读白名单、未命中允许规则或本会话前缀，沙箱关闭时最常见）；
  - MCP 工具调用（直调 `mcp__<server>__<tool>` 或 `mcp_call`）；
  - `web_fetch`、`web_search`。
- **哪些照旧直接问人（不交审查）**：危险命令、沙箱申请（联网或写到沙箱外）、`rules.json` 里写了 `prompt` 的命令、规则文件读不了时的兜底询问、`fileRules` 的 `prompt`、写到工作目录和追加目录之外、`ask_user` 和计划批准。
- **整轮不审查**：计划模式、审查轮（`review`）、只读角色子 agent（含 `explorer`）、非交互轮（`nonInteractive: true`，含 `canter exec`）整轮不发审查请求，行为保持不变（非交互照旧回「没人批」）。`canter exec` 不新增参数。
- **审查请求与模型**：用本会话当前的模型和服务商发一次独立的无工具、无历史请求，思考强度取该模型支持的最低档，不按服务商写特例。输入仅含工作目录、追加目录、沙箱状态、用户自己的输入（从新到旧，总长有上限，超限丢最早的；目标续跑轮计入目标原文；历史 `/review` 轮排除标题与首条审查输入，仅保留后续用户插话）和本次待审动作（shell 命令；MCP 服务名、工具名、工具说明与参数；`web_fetch` 完整网址含查询参数；`web_search` 查询词与参数），**绝不包含工具输出、文件内容、网页、模型回答或思考**。
- **结果、超时与出错**：审查只允许返回固定 JSON 格式的「批这一次（`approve`）」或「转给人（`ask`）」及一句理由；不能拒绝、不能「本会话都允许」、不能写 `rules.json`。格式不对、30 秒超时、请求出错、动作超长、子会话读取根会话用户上下文失败一律当「转给人」并附上原因。审查期间不持有会话锁，支持取消；审查返回后按最新档位和规则重新判定，已离开 `autoReview` 或规则变更时按新结果走、不使用审查结论。`PreToolUse` 钩子照旧在审查之前运行，被拦下则不发审查请求。
- **自动批的留痕**：不发 `request.opened` / `request.resolved`，会话不进入 `waiting_approval`，不触发 `PermissionRequest` 钩子。对应的 `commandExecution`、`mcpToolCall`、`webFetch`、`webSearch` 项目新增可选字段 `autoReview: { reason: string }`，随 `item.started` / `item.completed`、会话快照、重开与其它客户端同步。
- **转给人的理由**：照旧打开普通批准请求，可选项不变；`ApprovalRequest` 新增可选字段 `reviewReason?: string` 携带审查理由或超时/出错原因。
- **用量与遥测**：审查请求通过 `session.btwUsage` 记入会调用量与花费（不改动上下文占用或当前轮用量），私有遥测 `RequestPurpose` 新增 `autoReview`。
- **子 agent**：实时继承父会话的 `autoReview` 档位；子会话审查使用最上层根会话的用户原话，子会话收到的任务文字标明由主 agent 编写、仅作参考；审查用量记在子会话上；仅转给人的请求照旧转发为父会话的 `agent.request.opened`（保留 `reviewReason`）。
- **钩子**：`autoReview` 档位下钩子 stdin 的 `permission_mode` 为 `"autoReview"`。
- **兼容性**：旧客户端读到 `approvalPolicy: "autoReview"` 会按 `PermissionMode::Unknown`（未知档，客户端通常按最严处理）解析；`item.autoReview`、`ApprovalRequest.reviewReason` 与 `RequestPurpose::AutoReview` 均为可选或可落入 `Unknown`，旧客户端照常解析、忽略，旧事件与旧快照无这些字段时保持原样读取。

### 定时任务（P2-325，`schedules`）

`/v1/info.features` 增加 `"schedules"`，协议版本仍为 1。本机 Unix socket 和远程 TCP Bearer 认证共用同一套接口。

| 方法与路径 | 请求 | 响应 |
| --- | --- | --- |
| `GET /v1/schedules` | 无 | `ScheduleListResponse { timezone, data: Schedule[] }` |
| `POST /v1/schedules` | `ScheduleCreateParams` | `ScheduleResponse { timezone, schedule }` |
| `GET /v1/schedules/{id}` | 无 | `ScheduleResponse { timezone, schedule }` |
| `PATCH /v1/schedules/{id}` | `ScheduleUpdateParams` | `ScheduleResponse { timezone, schedule }` |
| `DELETE /v1/schedules/{id}` | 无 | `ScheduleDeleteResponse { id }` |
| `POST /v1/schedules/{id}/pause` | 无 | `ScheduleResponse { timezone, schedule }` |
| `POST /v1/schedules/{id}/resume` | 无 | `ScheduleResponse { timezone, schedule }` |
| `POST /v1/schedules/{id}/run` | 无 | `ScheduleRunResponse { run }` |
| `GET /v1/scheduleRuns?scheduleId=...&limit=...` | `ScheduleRunsParams` | `ScheduleRunListResponse { timezone, data: ScheduleRun[], unreadCount, waitingApprovalCount }` |
| `GET /v1/schedules/{id}/runs?limit=...` | `ScheduleRunsParams` | `ScheduleRunListResponse { timezone, data: ScheduleRun[], unreadCount, waitingApprovalCount }` |

- **任务结构（`Schedule`）**：`id`、`name`（创建时省略或留空由服务端从提示词首行截取）、可选 `kind`（会话种类，缺省 `code`）、`cwd`（写代码任务为服务端机器上的绝对路径，聊天任务为空串）、`prompt`（非空）、`schedule`（`ScheduleSpec`：`daily { hour, minute }`、`weekly { days, hour, minute }`、`cron { expression }`，其中 `cron` 为标准 5 段表达式，按服务端系统时区库计算）、可选 `model`（省略时运行时取服务端默认；`PATCH` 传空串清空回默认）、可选 `reasoningEffort`（省略时取模型默认；`PATCH` 传 `clearReasoningEffort: true` 清空）、`approvalPolicy`（默认 `autoReview`，`allowAll` 须显式指定）、`paused`、`nextRunAt`（Unix 毫秒，暂停时为 null）、可选 `nextRunUtcOffsetSeconds`（服务端系统时区在 `nextRunAt` 该时刻相对 UTC 的秒偏移，客户端直接按该偏移显示而不重算时区规则）、`createdAt`、`updatedAt`。响应同时给出 `timezone`（服务端机器的 IANA 时区名，未知时回退为目标时刻的固定偏移）。
- **目录与信任**：写代码任务在创建、修改目录及每次开跑前都检查 `cwd` 为绝对路径、存在、是目录且已被 `trusted_folders.json` 信任；不满足时拒绝创建/修改，也不会在未信任目录中运行。持久化在 `<CANTER_HOME>/schedules.json`（权限 0600，同目录临时文件同步后原子替换）。
- **到点开轮与会话来源**：服务端常驻墙上时间计时器定期核对（抗睡眠与改钟），到点新建普通顶层会话（名取任务名、目录按任务种类确定、模型/思考档位/权限档按任务设置、环境用服务端默认会话环境、按服务端配置套沙箱），以 `session.scheduled { schedule: { scheduleId, scheduleName, runId, trigger } }` 写入会话来源并体现在 `SessionSnapshot.schedule` 与 `SessionSummary.schedule`（均为可选，旧客户端忽略并视为普通会话），再以普通交互轮（`nonInteractive: false`）把提示词作为第一条用户消息发出。客户端未连接也照跑；手动触发 `POST /v1/schedules/{id}/run` 立即开一轮（暂停中的任务也可手动触发），`trigger` 记为 `manual`。
- **批准与升级**：定时开的轮按会话权限档走，不新增自动放行路径。`autoReview` 照 P2-323 审查并把任务提示词当作用户原话；转人或强制要人批的请求照常打开批准框，停着等任意客户端批，运行记录状态更新为 `waitingApproval`。定时开的轮照普通轮进入 `GET /v1/runningTurns`，`canter upgrade` 照现有规则等待。
- **重叠、错过与中断**：同一任务上一轮仍在 `running` 或 `waitingApproval` 时又到点，本次不启动，记 `skipped`；服务端未运行或机器睡眠期间错过的触发不补跑，按任务合并为一条 `missed`（含首个错过时间 `scheduledAt`、末次错过时间 `missedUntil`、合并次数 `missedCount` 和英文说明 `reason`），重启后从当前时间计算下一次；服务端停机或崩溃时仍在跑的记录标为 `interrupted`（不自动续跑）。
- **运行记录（`ScheduleRun`）与删除策略**：`id`、`scheduleId`、`scheduleName`、`trigger`（`scheduled` / `manual`）、`status`（`running` / `waitingApproval` / `completed` / `failed` / `interrupted` / `skipped` / `missed`）、`scheduledAt`、可选 `startedAt` / `utcOffsetSeconds`（服务端系统时区在 `startedAt ?? scheduledAt` 该时刻相对 UTC 的秒偏移）/ `completedAt` / `missedUntil` / `missedCount` / `sessionId` / `reason` / `cost`（`UsageCost`，取自本轮及本轮引起的附加请求如自动审查、提示建议的用量，未定价标 `unknown: true`）。`DELETE /v1/schedules/{id}` 仅删除任务定义、**保留既有运行记录**（每条记录保留 `scheduleName` 快照，已结束记录在文件中滚动保留最近 500 条，`running`/`waitingApproval` 活跃记录一直保留到结束），以便后续查看历史结果、花费并打开对应会话。找不到任务时返回 HTTP 404、`ErrorCode::ScheduleNotFound`（`"schedule_not_found"`）。
- **模型工具**：不向模型提供增、改、删定时任务的工具；任务仅由用户在 CLI、TUI 或其他客户端显式创建和管理。

#### 聊天任务（P2-346，`scheduleChat`）

客户端仅在 `GET /v1/info` 的 `features` 包含 `scheduleChat` 时提供创建聊天任务的入口。协议版本仍为 1。**建聊天任务时不要带 `cwd`**。旧服务端会忽略 `kind`，如果带了受信任的目录，就会建成有 shell 等工具的写代码任务。每天早上 8 点开一个聊天的 `POST /v1/schedules` 请求如下。

```json
{"kind":"chat","prompt":"给我最新的新闻","schedule":{"kind":"daily","hour":8,"minute":0}}
```

- `ScheduleCreateParams` 和 `Schedule` 的顶层 `kind` 指会话种类，`schedule.kind` 仍指时间规则。创建时省略顶层 `kind` 或传 `"code"` 必须给 `cwd`，照旧检查目录和信任。传 `"chat"` 时可省略 `cwd`，传了也忽略。传 `"work"` 或未知种类返回 HTTP 400 `invalid_request`。
- 种类创建后固定。`PATCH /v1/schedules/{id}` 带 `kind`，或为聊天任务传 `cwd`，都返回 HTTP 400 `invalid_request`。提示词等其他字段照常修改。
- 到点、手动运行和只跑一次都各开一个新聊天。服务端不检查任务目录和信任，按普通聊天准备独立目录和上传范围，使用相同的工具限制、系统提示和可读写的全局记忆。会话同时记录 `kind` 和定时来源，实际目录只在当次会话的 `settings.cwd` 中。四档批准规则、默认 `autoReview`、转人等待和后续触发的处理都与同一时间规则的写代码任务一致。
- 任务响应和 `schedules.json` 都为聊天任务写 `"kind":"chat"` 和必有的 `"cwd":""`，让旧客户端和旧服务端仍能读取。写代码任务省略 `kind`。读取旧文件或响应时，缺少或不认识的种类按 `code` 处理。
- 退回旧版后，聊天任务每次运行都会因目录为空而失败。旧版重写 `schedules.json` 会丢掉种类，再升级后需重建这些聊天任务。

#### 只跑一次（P2-327，`scheduleOnce`）

`/v1/info.features` 增加 `"scheduleOnce"`，协议版本仍为 1。

- **写法与能力名**：`ScheduleSpec` 新增 `{"kind":"once","at":<Unix 毫秒>}`，表示在指定绝对时间点运行一次。相对时长（如「30 分钟后」）和墙上时间由客户端换算成 Unix 毫秒再提交给服务端。不支持 `scheduleOnce` 的旧服务端不能接收 `once` 类型。
- **时间点已过**：创建或修改任务为 `once` 时，若 `at` 不晚于服务端当前时间，服务端拒绝并返回 HTTP 400、`ErrorCode::InvalidRequest`（`"invalid_request"`），`message` 为 `scheduled time is in the past`。
- **下一次与跑完自动暂停**：未暂停时，`nextRunAt` 为 `at`，`nextRunUtcOffsetSeconds` 为服务端系统时区在 `at` 时刻相对 UTC 的秒偏移。到点照现有流程开会话跑一轮（权限档、转人等批准、运行记录、花费均与重复任务一致）；开出这一轮后任务自动暂停（`paused: true`、`nextRunAt` 为 null、`updatedAt` 更新为触发时刻），任务保留在列表里，运行记录照留。`POST /v1/schedules/{id}/run` 手动跑一次照常可用，不触发自动暂停，也不影响原定的那一次。
- **错过补跑**：与重复任务不同，未暂停的 `once` 任务到点时若服务端未运行或机器睡眠，服务端恢复后会立即补跑这一次（不管晚了多久），不额外记 `missed`。运行记录的 `scheduledAt` 保留原定时间 `at`，`startedAt` 为实际启动时刻，`reason` 附一句英文说明（如 `Ran late: server was not running at the scheduled time`）。
- **等前一次跑完**：到点时该任务若已有活跃运行（`running` 或 `waitingApproval`，如手动 `Run Now` 尚未结束），不记 `skipped` 也不暂停，等前一次进入终态后再自动启动这一次。
- **暂停、恢复与改时间**：暂停中的 `once` 任务到点不跑。恢复（`POST /v1/schedules/{id}/resume` 或 `PATCH` 传 `paused: false`）时，若 `at` 仍在将来则照常等待到点；若 `at` 已不晚于现在则拒绝并返回 `ErrorCode::InvalidRequest`，`message` 为 `scheduled time has passed; edit the time first`。通过 `PATCH` 把 `schedule` 改到将来的 `once` 时间点时，若请求未显式传 `paused: true`，会顺带恢复（`paused: false`）。
- **`unknown` 兜底**：`ScheduleSpec` 增加 `#[serde(other)] Unknown`（序列化为 `{"kind":"unknown"}`）。客户端读到未来版本新增的任务类型时不会导致整张任务列表解码失败，该条显示为 `unknown` 且不可修改其时间；服务端收到 `unknown` 类型的创建或修改请求时返回 HTTP 400、`ErrorCode::InvalidRequest` 拒绝。

#### 定时结果提醒和已读（P2-326，`schedulesInbox`）

客户端从 `GET /v1/info` 的 `features` 检查 `schedulesInbox` 后可显示收件箱。协议版本仍为 1。每次运行有一个服务端共享的 `read` 布尔值。旧服务端或升级前文件中的记录缺少此字段时按已读处理。升级前文件里还停在 `running` 或 `waitingApproval` 的记录（旧服务端停机时留下的），新服务端启动时标为 `interrupted`，同样按已读处理。退回旧版后旧服务端重写文件会丢掉 `read` 字段，再升级回来时退回前的未读结果都按已读处理。

| `status` | 含义 | 进入该状态时 |
| --- | --- | --- |
| `running` | 已开始或批准结束后继续运行 | 已读 |
| `waitingApproval` | 这一轮停着等人处理批准 | 已读，计入等批准数 |
| `completed` | 这一轮已完成 | 未读 |
| `failed` | 开会话或运行失败 | 未读 |
| `interrupted` | 这一轮中断，包括服务端停机 | 未读 |
| `skipped` | 前一次仍在运行，本次跳过 | 已读 |
| `missed` | 错过了计划时刻，已记录时段 | 已读 |

`status` 以后可能新增。客户端应跳过不认识的状态所对应的处理，保留其余记录，有 `reason` 时显示其中的说明。

| 方法与路径 | 作用 | 返回 |
| --- | --- | --- |
| `GET /v1/scheduleRuns` | 全部任务，可传 `scheduleId` 限定一个任务 | `ScheduleRunListResponse` |
| `GET /v1/schedules/{id}/runs` | 该任务的运行记录，包含已删除任务的历史 | `ScheduleRunListResponse` |
| `POST /v1/scheduleRuns/{id}/read` | 标一条运行记录已读，路径使用运行 ID | `ScheduleInboxCounts`，全局计数 |
| `POST /v1/scheduleRuns/read` | 标当前所有运行记录已读 | `ScheduleInboxCounts`，全局计数 |
| `GET /v1/scheduleEvents` | 订阅整个服务端的结果提醒 | SSE，每个数据帧为一个 `ScheduleEvent` |

两个列表响应均含 `timezone`、`data`、`unreadCount` 和 `waitingApprovalCount`。两项计数按查询范围内**全部保留记录**计算，先于 `unread=true` 和 `limit`。只看未读时仍返回完整的等批准数。已结束记录滚动保留最近 500 条，未读结果滚掉时也从计数中消失。

两个 POST 都无需请求体，可重复调用。单条记录已滚掉或不存在时返回 HTTP 404（`schedule_not_found`）。只有这两个显式请求确认已读。恢复会话（`resume`）、读取快照、订阅 `GET /v1/events`（包括 `observe=true`）、列会话、读 `info`、查看运行列表和订阅提醒都不改已读。TUI 显示某次运行的会话时，以及结果到达而该会话已在前台时，会显式标这一条已读。终端报告失焦时，等用户回到前台再确认当前显示的结果。CLI 的 `canter schedule runs --unread` 只筛选，`canter schedule read <run-id>` 和 `canter schedule read --all` 确认已读。

`scheduleEvents` 在本机 Unix socket 和经过 Bearer 认证的远程 TCP 上均可用。订阅独立于会话，没有会话 ID，也不登记会话客户端或受管终端。每个 JSON 事件都带全局 `unreadCount`、`waitingApprovalCount`。按 `type` 分派，未知类型可忽略。

- `snapshot` 是每次连接及重连的第一帧。服务端在同一把状态锁内先登记订阅，再读取当前计数，后续变更从该快照连续送达。
- `runChanged` 在新建记录、状态转换及显式标一条已读时推送，另含 `runId`、`scheduleId`、`status` 和 `read`。等批准进入和退出都会推送，包括批准和拒绝后继续运行。客户端可按需重新查列表取得当前记录、原因及花费。
- `allRead` 在标全部已读时推一帧，只有类型和全局计数。
- 空闲时约每 15 秒发送一条保活注释。没有事件 ID 或历史回放，忽略 `Last-Event-ID`。连接断开（包括消费过慢）后重新订阅，按新首帧更新计数并按需重查列表。

## 会话搬到另一台机器（P2-334，`sessionMove`）

源服务端和目标服务端都必须在 `GET /v1/info.features` 中包含 `sessionMove`，客户端才显示搬运入口。`chat` 使用基础能力，搬运 `code` 时两端还须具备 `sessionMoveCode`。搬运 `work` 时两端还须具备 `sessionMoveWork`。协议版本仍为 1。

`GET /v1/info.limits` 新增可选字段 `moveBundleMaxBytes`（本版为 `268435456`，即 256 MiB），表示单次搬运压缩包的最大字节数；旧服务端省略此字段。

### 快照、摘要与事件

`SessionSnapshot` 和 `SessionSummary` 新增两个可选字段（从未搬运过的会话省略）：

- `move?: { state: "moving" | "movedOut", target?: string }`：仅在正在搬出（`moving`）或已搬走只读（`movedOut`）时出现；活跃会话省略。`target` 为确认时客户端传入的目标显示名（如 `"5090"`）。
- `movedFrom?: string`：最近一次搬入此服务端的源显示名（如 `"Mac"`）；从未搬入过时省略。

新增四个事件（未知事件沿用 `EventPayload::Unknown` 忽略）：

| 事件 `type` | 是否落盘 | 载荷字段 | 含义 |
| --- | --- | --- | --- |
| `session.moving` | 否（`seq: 0`，瞬态） | `{ moving: bool, target?: string }` | 源端进入或退出搬运中；不推进回放游标。客户端据此把输入框变灰或恢复。 |
| `session.movedOut` | 是 | `{ target: string }` | 源端确认已搬到 `target`，从此只读；侧栏标 `Moved to <target>`。 |
| `session.movedIn` | 是 | `{ from: string }` | 目标端生效，清除 `move` 并写入 `movedFrom: from`。 |
| `session.moveReclaimed` | 是 | 无 | 源端收回已搬出的会话，清除 `move`，会话恢复可续接。 |

### 两步搬运流程与失败收拾

两台服务端互不相连，包由客户端流式从源下载并流式上传到目标（不把整包读进内存；不做断点续传，失败整包重来）。未确认的导出包和未生效的暂存导入默认 10 分钟后自动超时清理。

| 步骤 | 接口与参数 | 成功响应与状态 | 失败后客户端如何收拾 | 搬回（move-back）说明 |
| --- | --- | --- | --- | --- |
| 0. 预检（源 A） | `GET /v1/sessions/{id}/move/check` | 200 `{ eligible, reason?, message?, backgroundCommands? }`。只做便宜检查，不打包；状态不变。 | 若 `reason: "backgroundCommands"`，客户端可提供「全部停掉再搬」，调 `POST /v1/sessions/{id}/backgroundCommands/stop` 后重检。 | 相同（在 B 上调）。 |
| 1. 准备（源 A） | `POST /v1/sessions/{id}/move/prepare`<br>可选 JSON `{ target? }` | 200 `{ moveId, sizeBytes, lastEventSeq, expiresAt }`。<br>A 打包完成，会话进入 `moving`（推送 `session.moving`），拒绝新输入。 | 若报 413 `tooLarge` 或其他错误，A 已自动清理临时包并恢复状态，无需再调取消。若 `sizeBytes` 超出目标 `limits.moveBundleMaxBytes`，调 `POST /v1/sessions/{id}/move/cancel` 后中止。 | 相同（在 B 上打包整个目录，含在 B 新跑的轮次）。 |
| 2a. 流式下载（源 A） | `GET /v1/sessions/{id}/move/bundle/{moveId}` | 200 `application/octet-stream`，带准确 `Content-Length`（不叠加 HTTP gzip 压缩）。可流式直接转发给 2b。 | 中断或失败时，向 A 调 `POST /v1/sessions/{id}/move/cancel { moveId }` 解冻并删临时包；整包重试前需重新准备或趁未过期重试下载。 | 相同。 |
| 2b. 流式导入（目标 B） | `POST /v1/sessions/move/import[?model=<模型>]`<br>请求体为 2a 原始字节，`Content-Type: application/octet-stream` | 200 `{ importId, sessionId, kind, model, moveBack, expiresAt }`。<br>B 解包并校验完成，存于暂存区（**未生效**，不进会话列表）。 | B 自动清理半截上传与暂存目录；客户端向 A 调 `POST /v1/sessions/{id}/move/cancel { moveId }` 解冻 A。若 B 回 `modelUnavailable`（附 `availableModels`），客户端让用户选好模型后带 `?model=...` 重新走准备与导入。 | A 认出同 ID 且本地处于 `movedOut`，核对本地冻结前缀与包前半段一致后返回 `moveBack: true`；不一致回 409 `historyDiverged`，本地非 `movedOut` 或回收处已有同 ID（根或子会话）回 409 `sessionExists`。 |
| 3. 源确认（源 A） | `POST /v1/sessions/{id}/move/confirm`<br>`{ moveId, target }` | 200 `{ eventSeq, target, tailEvents? }`。<br>A 落盘 `session.movedOut { target }` 并关闭会话（只读），删临时包，返回打包后新增的尾部事件 `tailEvents`。支持同 `moveId` 幂等重试。 | 报错时先读 `GET /v1/sessions/{id}` 核对 A 是否已落盘 `movedOut`：若已确认则重试 `confirm` 取回 `tailEvents` 并继续第 4 步；若确认未落盘再向 B 调 `POST /v1/sessions/move/import/{importId}/cancel` 并向 A 调 `cancel`。 | 相同（B 落盘 `session.movedOut { target }` 变只读，**不自动删除**；用户要删走 `POST /v1/sessions/{id}/trash`）。 |
| 4. 目标生效（目标 B） | `POST /v1/sessions/{id}/move/activate`<br>`{ importId, from, to?, tailEvents }` | 200 `{ session, eventSeq, warnings? }`。<br>B 安装会话目录、上传文件与 Chat 目录，先校验并原样接上源端确认提交的完整 `tailEvents`（缺失或不完整回 400 `invalidBundle`），再落盘 `session.movedIn { from }`、更新后 `cwd`/模型、清空旧 `additionalDirectories`（并记入 `warnings`）、写入回退分界和搬家说明，会话处于 `closed` 可立即 `resume`（首次续接保留源端沙箱选择）。支持同 `importId` 幂等重试。 | 临时网络/5xx 错误可重试 `activate`；仍失败时向 B 调 `POST /v1/sessions/move/import/{importId}/cancel`（若 B 正在生效、已生效或无法确认取消将返回 409 冲突，不回成功）。**只有 B 取消确实成功时**才向 A 调 `POST /v1/sessions/{id}/move/reclaim { moveId? }` 收回会话；否则保留 A 只读以避免双写。 | A 先将旧目录改名备份，再换入新目录并提交 `tailEvents` 与 `session.movedIn`；全部成功后删备份，任一步失败自动回滚备份且保留 `importId` 供重试。搬回时核对 A 已发出的整个冻结前缀（含 `movedOut` 及尾部），不匹配回 409 `historyDiverged` 并保留原副本；搬回后 A 上已发出的事件序号不被改写，客户端从旧游标续读与完整快照一致。 |

### Code 的附加步骤（P2-335，`sessionMoveCode`）

沿用上表的 URL、错误体和两步确认。Git 数据与会话共用包的大小限制，每个子会话也经同一次确认和生效。

| 步骤 | Code 新增字段和客户端动作 | 搬回原机器 A |
| --- | --- | --- |
| 0. 预检 | 成功响应另含 `requiredCapability: "sessionMoveCode"`。客户端核对双方的 features。非 Git 目录回 `gitUnsupported`，消息为 `The session directory is not a Git repository.`。子模块、LFS、合并和变基中的仓库也会给出具体原因。 | 在 B 上做相同检查。 |
| 1–2a. 准备与下载 | 本机私有保存出发时的分支、HEAD、暂存树、工作树、仓库根和 cwd。包内含 Git bundle，两棵树保留暂存边界，包含未跟踪的非忽略文件。包超过上限回 413。可用 `includeGitHistory: true` 准备一份含完整可达历史的包。 | 使用 B 的新提交和工作状态准备。 |
| 2b. 导入 | 响应另含 `workspacePath`（目标 worktree 根的绝对路径）。首次接收该仓库时附 `workspaceAction: "directoryConfirmationRequired"`，客户端展示路径并等用户确认。相同远端已有经确认的受管克隆时省略该字段。 | 通常只回原目录。若 A 的工作区已改变或传入 HEAD 无法快进，回 `workspaceAction: "workspaceChanged"` 和新 worktree 的候选目录。显示「留在 B」「搬到 A 的新 worktree」。 |
| 2b 后取消 | 用户取消时，先在目标取消暂存导入，再在源端取消准备。 | 「留在 B」走此流程。 |
| 3. 确认 | 同一个 `tailEvents` 数组包含根和子会话的尾部。每个事件带自己的 `sessionId`，每个成员的 seq 独立连续。父会话尾部还可能有子 agent 关闭时的 `agent.updated`。客户端原样转交整份数组。 | 相同。 |
| 4. 生效 | 确认新目录时传 `acceptedDirectory: workspacePath`。服务端从已知会话中寻找相同远端 URL 的本地克隆，使用独立的 detached worktree。已有其他克隆时也可传 `existingClone`（目标机器绝对路径或 `~/…`）；服务端核对远端 URL。首次缺少克隆时用目标机器的凭据 clone，纯本地仓库从包初始化。 | 用原目录时省略目录选择字段。另建 worktree 时传 `newWorktree: true` 和确认的 `acceptedDirectory`。生效再次检查原工作区，发现变化会回 409 `workspaceChanged`；按步骤 4 取消暂存和收回源端，再搬时重新选择。原目录写入前创建备份引用。 |

若目标缺少增量包依赖的提交，导入或生效回 409 `gitBaseMissing`。导入失败时取消准备；生效失败时按步骤 4 取消导入并收回源端，再带 `includeGitHistory: true` 从准备开始重试一次。

所有成员使用目标工作目录，保留可用模型或应用用户选定的替代模型，清空旧的附加目录并写入搬家说明及文件回退分界。CLI 和 TUI 的 `--clone <目标克隆目录>` 可指定尚未用于 canter 会话的克隆。例如 `/move 5090 --clone ~/src/project`。

### Work 的附加步骤（P2-336，`sessionMoveWork`）

| 步骤 | 搬到 B | 搬回 A |
| --- | --- | --- |
| 0. 预检 | 成功响应附 `requiredCapability: "sessionMoveWork"`。客户端核对两端能力。 | 在 B 做相同检查。 |
| 1–2a. 准备与下载 | 包内的 Work 分区包含整个文件夹及清单。遇到符号链接、特殊文件或不可读项时停止并显示路径。文件夹与其他分区共用 256 MiB 压缩、1 GiB 解压、10,000 项限制，超过任一项回 413 `tooLarge`。 | B 用导入基线与当前文件夹比对，记录增、改、删。 |
| 2b. 导入 | 返回 `workspacePath` 和 `workspaceAction: "directoryConfirmationRequired"`。客户端展示目标目录供确认。 | 返回 A 的原目录。A 上从搬走起有变化的相对路径列入 `workConflicts: string[]`，同时返回 `workspaceAction: "workspaceChanged"`。可选的 `workConflictDetails` 按路径说明两端的变化，见下例。无冲突时省略这三个字段。 |
| 3. 源确认 | 用户确认目录后走原有确认流程。 | 客户端显示每个路径的变化和选项后果。用户可逐项选择，也可对当前及其余路径一次选择保留 A 的状态。选完才确认。取消时在目标取消导入、源端取消准备。 |
| 4. 生效 | 提交 `acceptedDirectory: workspacePath` 及必填的 `tailEvents`。B 在受管根目录中创建目录并保存导入基线。 | 传 `workChoices`，例如 `{"docs/budget.xlsx":"keepLocal","obsolete.txt":"useIncoming"}`。键必须与本次冲突路径完全一致。无冲突可省略。A 又有变化或选择不全回 409 `workspaceChanged`。若选择会挤掉传入的父项或子项，写入前回 409 `invalid_decision`，消息指出两条路径。可用同一暂存导入重新提交兼容的选择。CLI 和 TUI 会取消暂存并收回源会话，用户可再搬一次重选。 |

例如 `"workConflictDetails": {"draft.txt": {"local": "modified", "incoming": "unchanged"}}` 表示搬走后只有 A 改过草稿。此时选 `useIncoming` 会丢弃 A 的编辑，恢复搬走前的版本。若只有 A 新增了路径，选它会删除该路径；若只有 A 删除了路径，选它会恢复该路径。`local` 取 `added`、`modified` 或 `deleted`；`incoming` 取 `unchanged`、`modified`（B 新增或修改）或 `deleted`。旧服务端省略详情时，客户端仍按 `workConflicts` 逐项询问，提示采用源端状态可能覆盖或删除目标路径。

### 同 ID 多端共存与只读约束

- **同一个会话 ID 同时出现在两台服务端上是预期行为**：搬走后源端保留只读的 `movedOut` 副本，目标端拥有活跃副本（搬回后亦然）。客户端应按服务器分开缓存会话状态与事件流，不要把同 ID 视为冲突。
- **只读拒绝**：处于 `movedOut` 的会话收到 `POST /input`、`POST /resume`、`POST /rewind`、`GET /rewind`、`POST /rewind/preview`、`POST /compact`、`POST/DELETE /goal`、`POST /goal/pause|resume`、`POST /shellCommand`、`PATCH /v1/sessions/{id}`、`POST /sandbox`、`POST /btw`、`POST /handoff`、`POST /files` 时，返回 HTTP 409、`code: "conflict"`、`reason: "sessionMoved"`，英文原话如 `This session was moved to 5090. Continue it there.`（旧客户端直接展示 `message`）。只读查看（`GET /v1/sessions/{id}`、`GET /v1/events`）、分叉（`POST /v1/sessions/{id}/fork`）与移入回收站（`POST /v1/sessions/{id}/trash`）仍允许。
- **回退分界**：搬入后的会话对搬家前的轮次只允许回退对话、不允许回退文件（`GET /rewind` 中 `fileCount` 为 0；仅退文件返回 400；退对话+文件只退对话不改文件）。

### 错误体与原因码

搬运相关错误及已搬走会话的只读拒绝使用 `SessionMoveError`：`{ code, message, reason?, availableModels?, backgroundCommands? }`。

| HTTP | `code` | `reason` | 条件 |
| --- | --- | --- | --- |
| 200（预检）/ 409 | `conflict` | `busy` | 会话正在执行轮次、有排队/插话、btw/handoff、目标待续跑，或正在搬运中 |
| 200（预检）/ 409 | `conflict` | `pendingRequest` | 会话有未处理的批准或提问请求 |
| 200（预检）/ 409 | `conflict` | `backgroundCommands` | 有运行中的后台命令，附 `backgroundCommands` 列表 |
| 200（预检）/ 409 | `conflict` | `subagentsRunning` | 有运行中或等批准的子 agent |
| 200（预检）/ 400 | `invalid_request` | `kindNotSupported` | 源端当前不支持搬运此会话种类 |
| 200（预检）/ 400 | `invalid_request` | `gitUnsupported` | Code 的 cwd 不是 Git 工作区，或仓库状态不支持搬运 |
| 200（预检）/ 400 | `invalid_request` | `subagentSession` | 试图直接搬运子 agent 会话（须搬父会话） |
| 409 | `conflict` | `gitBaseMissing` | 本机仓库缺少增量包的前置提交，完整历史重试仍受包大小上限约束 |
| 409 | `conflict` | `workspaceChanged` / `directoryConfirmationRequired` | 生效时原工作区已改变，或尚未确认目标目录 |
| 409 | `invalid_decision` | 省略 | Work 搬回时无法同时保留选定的父路径状态和子路径内容 |
| 413 | `invalid_request` | `tooLarge` | 压缩包超过 `limits.moveBundleMaxBytes`、解压内容超限，或 Work 包超过 10,000 项 |
| 400 | `invalid_request` | `modelUnavailable` | 目标未配置该模型，附 `availableModels` 列表 |
| 400 | `invalid_request` | `capabilityMissing` | 目标缺少包所需的搬运能力或不支持该会话种类 |
| 400 | `invalid_request` | `invalidBundle` | 包损坏、版本不支持、校验和或事件重放校验失败、上传不完整 |
| 408 | `invalid_request` | 省略 | 导入上传连续 60 秒未收到数据 |
| 409 | `conflict` | `sessionMoved` | 会话已搬走（只读拒绝或重复搬出/取消已确认的搬运） |
| 409 | `conflict` | `sessionExists` | 目标已存在同 ID 且非 `movedOut` 状态的会话 |
| 409 | `conflict` | `historyDiverged` | 搬回时包的前半段历史与目标冻结副本不一致 |
| 404 / 409 | `invalid_request` / `conflict` | `moveNotFound` | `moveId` 或 `importId` 不存在或已过期 |
