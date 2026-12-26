# 任务：加 `canter balance`，查 DeepSeek 官方 API 还剩多少余额

2026-12-26，canter/main 写；交给 canter/dev-p2-341（Codex，gpt-6.3-astra / xhigh）。
路由：常规 / 交叉审查要 / 影响面：碰要害（路由：常规（置信 0.34）、要、碰要害：防 API key 进输出和日志）；交叉审查交 Claude Code（review-claude，opus[1m] / xhigh）。
类型：功能变更
依据：paddock 要在总览页和菜单栏显示 DeepSeek 余额；key 归 canter 管，所以 canter 出一条只读命令，paddock 只调用、只显示。本件只做 canter 这边。
提示：围绕已确认的使用目标完成变更，优先沿用现有机制。
你是被委派的 agent：照本文件做，不要再开别的 agent。
执行：派出

## 用户原话

- 没有直接的原话。下面是 paddock/main 12-26 转来的需求（说是用户让它直接送来的）：「用户想在 paddock 的总览页和菜单栏看到 DeepSeek 官方 API 还剩多少余额。」「能输出 JSON，给出是哪一家、币种（CNY 或 USD）、总余额、其中赠送和充值各多少、够不够继续调用、什么时候取到的。没配 DeepSeek 官方、查不到或超时，要说清原因，不要当成 0。输出、报错和日志里都不能带 key。」

## 先读

- `docs/DESIGN.md` 第 8 条里「Doctor 自检（P2-224）」一段，和第 23 条「功能核心不绑定 DeepSeek」。
- `crates/canter-server/src/config.rs` 的 `Config::options()`：怎么认出 DeepSeek 官方那一家、取它的 key（给搜网页用）。
- `crates/canter-server/src/doctor.rs` 的 `provider()`：拿 key 发请求、key 不进错误信息的现成写法；`crates/canter-tools/src/web_search/deepseek.rs`：响应大小上限的写法。
- `crates/canter/src/doctor.rs` 的 `run()`：服务端没在跑时不启动它的写法；`crates/canter-tui/src/client.rs` 的 `doctor()`：先看能力名再请求。
- DeepSeek 文档 https://api-docs.deepseek.com/api/get-user-balance 。主控 12-26 查过：`GET https://api.deepseek.com/user/balance`，返回 `{"is_available": true, "balance_infos": [{"currency": "CNY", "total_balance": "110.00", "granted_balance": "10.00", "topped_up_balance": "100.00"}]}`，金额是字符串。请求头在余额那页没写，按它快速开始页的 `Authorization: Bearer <key>`。

## 在哪里干活

- worktree：`../canter-worktrees/p2-341`，分支 `p2-341`（已从 main 建好）。
- 编译目录：命令前加 `CARGO_TARGET_DIR=$HOME/Developer/personal_projs/canter-worktrees/.target/p2-341`。

## 要做的

1. **服务端接口**：只读 `GET /v1/balance`，能力名 `balance`。用当前生效的配置（改配置热重载后跟着变），每次请求都现查，不缓存。
2. **认哪一家**：和搜网页同一条规则（`base_url` 是 `https://api.deepseek.com` 的那一家，有几家取第一家），两处共用一份代码，不写两遍。请求地址固定为官方地址，不从配置拼。
3. **返回**：HTTP 200，两种样子，用 `status` 区分。字段名就用下面这些，paddock 会照着解析：

   ```json
   {"status":"ok","provider":"deepseek","available":true,
    "balances":[{"currency":"CNY","total":"110.00","granted":"10.00","toppedUp":"100.00"}],
    "fetchedAt":1798285796911}
   ```

   ```json
   {"status":"error","code":"timeout","message":"DeepSeek did not answer within 10 seconds."}
   ```

   - `provider` 固定写 `deepseek`，不是配置里起的名字。金额原样保留字符串，不转浮点。`balances` 是数组，一个账户可能同时有 CNY 和 USD。`fetchedAt` 是 Unix 毫秒，和协议里别的时间一样。
   - 服务端给的 `code`：`notConfigured`（没配官方 DeepSeek，或没有 key）、`authenticationFailed`（401、403，或 key 不能放进请求头）、`rateLimited`（429）、`timeout`、`network`（连不上）、`upstreamError`（别的 HTTP 状态，`message` 写状态码）、`invalidResponse`（格式不对、`balance_infos` 是空的、金额不是数字）。
   - `message` 是英文，一句话。余额查不到时没有金额字段，不拿 0 顶替。
4. **请求**：总时限 10 秒，不重试，不跟随重定向，响应有大小上限；代理照 doctor 和搜网页现在的做法。
5. **命令**：`canter balance [--json]`，支持 `--server <name>`，别的参数报错。
   - `--json`：不管成没成，stdout 都只有一个上面那样的 JSON 对象；版本提示之类照旧走 stderr。
   - 不带 `--json`：给人看的英文，例如 `DeepSeek balance: CNY 110.00 (granted 10.00, topped up 100.00)`，每个币种一行；`available` 是 false 时加一行 `Not enough balance for API calls.`；出错时把 `message` 写到 stderr。
   - 查到了退出码 0（余额不够也算查到），没查到退出码 1。
   - 服务端没在跑时不启动它，回 `code` 为 `serverNotRunning`。服务端没有 `balance` 能力时回 `serverTooOld`，`message` 沿用现有的升级提示。别的连不上服务端的情况回 `serverUnreachable`。这三个 code 只由命令给出。
6. **key 不外露**：stdout、stderr、服务端日志、接口返回和 `Debug` 输出里都没有 key；上游的响应正文和 reqwest 的错误原文不往外带。
7. **文档**：`canter --help`、`docs/usage.md`（命令列表和说明）、协议 README（路径、字段、错误码、能力名）；DESIGN 加一条，写明这是只有 DeepSeek 才有的能力、没配就回 `notConfigured`、不影响别的功能，以及为什么不缓存、为什么不启动服务端。协议的生成文件照现有办法更新。

## 怎么算做完

- 「能输出 JSON，给出是哪一家、币种（CNY 或 USD）、总余额、其中赠送和充值各多少、够不够继续调用、什么时候取到的。」
- 「没配 DeepSeek 官方、查不到或超时，要说清原因，不要当成 0。」
- 「输出、报错和日志里都不能带 key。」
- 验证只做这些：
  - 用本机假服务端回放，针对这件活的测试：查到（一个币种、两个币种、`is_available` 为 false）；每个 `code` 各一条；配置热重载换了 key 后用新的；`canter balance --json` 走通一遍，服务端没在跑时不会被启动；以上输出里没有测试用的 key。测试要把请求指到假服务端时，只在测试代码里注入地址，不加用户能配的选项。
  - 改到的包各自全部测试跑一次（`cargo nextest run -p <包>`），`cargo clippy --all-targets -- -D warnings`、`cargo fmt --check`、`git diff --check`。
  - 觉得不够，在回复里说，不要自己加。

## 不要做

- 不加缓存、定时轮询、余额提醒；不在 canter 终端界面里显示余额；不改 `canter usage`。
- 不接别家的余额；核心逻辑（会话、工具、压缩等）里不按 DeepSeek 的名字、地址或字段分支。
- 不改现有接口、事件、存盘格式和协议版本。现有测试不改断言、不删；`/v1/info` 能力列表那类因为新增一项必须跟着改的可以直接补，别的要改断言才停下来问主控。
- 不为 paddock 写特例，不改 paddock。
- 不真调 DeepSeek，不读用户的 `~/.canter`；测试用临时 HOME、临时状态目录和端口。
- 不要按项目名或路径批量杀进程（`pkill -f canter` 这类）。停自己起的服务用起的时候记下的 PID。
- 碰到要拿主意的事，停下来，在回复里写清问题、可选办法和你的建议，然后结束这一轮，等主控回复再接着做；不在自己窗口里问用户，不开着命令等，不要自己换别的办法。主控的决定写进完成记录。
- 不合并到 main，不推送。只在 `p2-341` 上提交。

## 做完

在本文件末尾追加「## 完成记录」（在你的分支里提交）：做了什么、验证了什么、拿主意的地方、没做的事、踩过的坑，各几句话。踩过的坑指试了不行、换了办法的，工具或环境的行为和预想不一样的；没有就写「没有」，不要凑。回复里只写这几样，加上有没有要主控决定的事。命令都在前台跑完，全部做完后，回复最后一行写 DONE。

## 完成记录

- 做了什么：新增只读 `GET /v1/balance`、`balance` 能力和 `canter balance [--json] [--server <name>]`。与搜网页共用官方地址识别规则，按当前生效配置现查，保留各币种金额字符串。补了帮助、用法、协议 README 和 DESIGN，更新了 JSON Schema 和 TypeScript 生成文件。
- 验证了什么：先确认原命令没有 JSON 输出、原服务端不支持余额查询。实现后用本机假服务回放单币种、双币种、余额不足、热重载换 key 和全部十个错误码，检查接口、Debug、日志、命令输出和离线不拉起服务端。逐包跑 `cargo nextest run -p <包>`，canter-protocol 75、canter-server 575、canter-tui 787、canter 294 项通过。canter-server 原有 4 项手动基准和 1 项 LSP 时序测试标为忽略。严格 Clippy、`cargo fmt --check`、`git diff --check` 通过。
- 拿主意的地方：上游响应限 64 KiB，同时检查声明长度和分块累计长度。只接受 CNY、USD 和十进制金额字符串，不转浮点。测试编译才允许注入本机回放端口，正常构建固定请求官方地址。没有需要主控决定的事。
- 没做的事：真实 DeepSeek 调用 0 次，没读用户的 `~/.canter`。没加缓存、轮询、提醒或终端界面展示，没改 `canter usage`、协议版本或其他仓库。未合并、未推送。
- 踩过的坑：最初的临时目录清理命令被执行环境拦下，改用 `rmdir` 只清理本次测试创建的空目录，后续命令均在前台跑完。

## 主控审查（12-26，canter/main）

- 看了 diff：只加了接口、能力名、命令和文档；认 DeepSeek 官方那一家的规则从 `Config::options()` 抽成 `deepseek_key()`，搜网页的行为没变。查不到时返回里没有金额字段，错误信息都是固定句子，不带上游正文和 key。对方列的取舍都同意（响应限 64 KiB、只认 CNY 和 USD、测试编译才能换地址）。
- 交叉审查（Claude Code，opus[1m] / xhigh）：可以合并，必须改 0 条，建议改 1 条，可以不改 2 条。
  - 建议改的采纳，主控直接改了：`--server` 名字写错、令牌不对、协议版本不同时，`message` 原来一律是 `Could not reach the canter server.`，现在给出原来的说明，`code` 仍是 `serverUnreachable`。先加断言确认失败，再改。
  - 可以不改的两条没动：`base_url` 带 `/v1` 时 `notConfigured` 的说明会误导；`README.md` 和 `docs/remote.md` 的例子没提这条命令。
- 合并前全套（在改上面那处之前跑的）：`cargo nextest run --all-targets` 2449 项全过，50 项跳过；`cargo test --doc --workspace` 通过。改完后重跑 `canter` 包的测试、clippy、fmt、diff check。
- 12-26 20:26 Mac 用 `canter upgrade` 升到 `b7fee31`（备份 `a6056eb`）；5090、gcp 没升。20:27 `canter balance --json` 真查一次 DeepSeek 官方接口，查询成功；用户和网页上的余额对过，「余额对上了」。已通知 paddock/main 可以接。
- 结果：一次过
