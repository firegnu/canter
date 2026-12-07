# 任务：上游查询带上 remote 的地址

2026-12-07，canter/main 交给 canter/dev-p2-319（Codex，gpt-6.2-astra / xhigh）。
路由：碰要害 / 交叉审查要 / 影响面：碰要害（路由：常规（置信 0.29）、要、碰要害）
依据：rein 需求第 24 条（rein 仓库 `docs/canter需求.md`，rein P3-85，rein main `0204146`）。在 P2-316 的 `GET /v1/sessions/{id}/workspace/upstream` 回答里另加每个 remote 的地址，加一个能力名。不改现有字段和其他接口。
类型：功能变更
执行：派出
提示：围绕已确认的使用目标完成变更，优先沿用现有机制。
你是被委派的 agent：照本文件做，不要再开别的 agent。

## 用户原话

- 用户 12-7（经 rein 主控）：「送第 24 条」。
- rein 转来的需求要点（第 24 节，字段名、能力名由 canter 定）：上游查询**另加一个字段**给出每个 remote 的地址（`git remote get-url <名字>` 的 fetch 地址，已按 `insteadOf` 改写）；现有 `remotes` 照旧不动，协议版本仍为 1；给一个新能力名，rein 按它判断。只读仓库配置，不联网、不 fetch，沿用上游查询的环境加固和 5 秒限时。**`https://user:token@host/…` 里的 `user:token@` 不能出现在回答里**；ssh 写法 `git@host:path` 的 `git@` 留或去由 canter 定，写进 README。本地路径、`file://` 照原样给。
- 为什么（rein 12-7）：rein P3-85 要在 Mac 右栏显示分支的 PR、检查、review，从地址认出仓库在哪个网站，用 Mac 自己的 `gh` 去问；仓库不一定在 GitHub（用户：「但是这些repo不一定在github上。」）。有了地址，连本机和连远程服务器走同一套。

## 先读

- `CLAUDE.md`（仓库根）的「规矩」。
- `crates/canter-protocol/README.md`「会话工作区 git 写操作（P2-316）」，尤其 `GET /upstream` 一行和「上游查询沿用只读 Git 的环境加固……」一段。
- `crates/canter-server/src/workspace/write/remote.rs` 的 `upstream`；`crates/canter-protocol/src/workspace_git.rs` 的 `WorkspaceUpstream`；`crates/canter-server/src/http.rs` 里 `workspaceDiscardExpect` 附近的能力列表。
- 测试照 `crates/canter-server/src/workspace_git_tests.rs` 里上游查询的几条。

## 在哪里干活

- worktree：`../canter-worktrees/p2-319`，分支 `p2-319`（已从 main 建好）。
- 编译目录：命令前加 `CARGO_TARGET_DIR=$HOME/Developer/personal_projs/canter-worktrees/.target/p2-319`。
- 测试用临时 HOME、`CANTER_HOME` 和仓库，不碰用户真实的目录、配置和凭证。

## 要做的

1. **新字段**：`WorkspaceUpstream` 加 `remoteUrls`：数组，每项 `{name, url}`，顺序和 `remotes` 一样。`url` 取 `git remote get-url <名字>` 的结果（fetch 地址，Git 已按 `insteadOf` 改写），沿用上游查询现有的 `git::command` 环境和 5 秒限时；某个 remote 拿不到地址（Git 报错）时这一项 `url` 为 null，不让整个查询失败。`remotes` 不动。
2. **去掉账号密码**：带 `scheme://` 的地址，去掉 `://` 之后、第一个 `/` 之前那段里最后一个 `@` 及其前面的部分（整个 userinfo，账号和密码一起去，`ssh://git@host/x` 也变 `ssh://host/x`）。scp 写法 `git@host:path`、本地路径、`file://` 照原样给。去的是最终输出（`insteadOf` 改写后带进来的账号密码也去掉）。
3. **能力名**：`/v1/info.features` 加 `workspaceRemoteUrls`。
4. **协议类型和文档**：生成物（JSON Schema、TypeScript）跟着更新。协议 README 的 P2-316 一节：`GET /upstream` 一行加 `remoteUrls`，写明能力名、取的是哪个地址、`url` 为 null 的情况、去掉账号密码的规则（`scheme://` 去整个 userinfo，scp 写法的 `git@` 保留）、本地路径照原样。DESIGN 不用改。

## 怎么算做完

- rein 要的：上游查询另有一个字段给出每个 remote 的 fetch 地址，现有 `remotes` 不动，有新能力名；`https://user:token@host/…` 的 `user:token@` 不出现在回答里；本地路径、`file://` 照原样；只读、不联网；字段名、能力名、ssh 的处理写进 README。
- 其他接口、响应、错误格式、协议版本不变。
- 验证只做这些（针对测试含边角用例，再跑相关 crate 的测试一次）：
  - 针对这件活的测试：一个 `https://user:token@host/o/r.git` 的 remote 回 `https://host/o/r.git`，回答全文里不含 token；scp 写法、本地路径、`file://` 原样；`insteadOf` 改写后的地址（改写目标带账号密码时也去掉）；没有 remote 时 `remoteUrls` 为空数组；拿不到地址的 remote `url` 为 null，其余照常；现有上游查询的测试只加新字段的断言；`features` 含 `workspaceRemoteUrls`。
  - `cargo nextest run -p canter-server`、`cargo nextest run -p canter-protocol`；
  - `cargo clippy --all-targets -- -D warnings`、`cargo fmt --check`、`git diff --check`；
  - 不跑全套。觉得不够，在回复里说，不要自己加。

## 不要做

- 不改 `remotes`、上游查询的其他字段和计算，不改其他接口和响应，不加新的 `ErrorCode`；不改 `git::command` 和现有查询的超时、环境。
- 不 fetch、不联网，不调 `gh`，不识别网站（认 GitHub、GitLab 是 rein 的事）。
- 不改终端代码、会话、事件、配置。
- 不针对某一家模型写特例。
- 不调真实的模型接口；测试不碰用户的 `~/.canter`、真实 HOME、真实的 git 配置和凭证；测试里的令牌用明显假的字符串。
- 不要按项目名或路径批量杀进程（`pkill -f canter` 这类）：主控和别的 agent 的进程命令行里都带着项目名和工作目录，一条命令能把它们全杀掉。停自己起的服务用起的时候记下的 PID。
- 碰到要拿主意的事，停下来，在回复里写清问题、可选办法和你的建议，然后结束这一轮，等主控回复再接着做；不在自己窗口里问用户，不开着命令等，不要自己换别的办法。主控的决定写进完成记录。
- 不合并到 main，不推送。只在 `p2-319` 上提交。

## 做完

在本文件末尾追加「## 完成记录」（在你的分支里提交）：做了什么、验证了什么、拿主意的地方、没做的事、踩过的坑，各几句话。踩过的坑指试了不行、换了办法的，工具或环境的行为和预想不一样的；没有就写「没有」，不要凑。回复里只写这几样，加上有没有要主控决定的事。命令都在前台跑完，全部做完后，回复最后一行写 DONE。

## 完成记录

- 上游查询按 `remotes` 的顺序返回 `remoteUrls`，在原有只读 Git 环境和整次 5 秒限时内逐个读取 fetch 地址。单项读取失败回 `url: null`。服务端声明 `workspaceRemoteUrls`，协议 README、JSON Schema 和 TypeScript 已同步。
- 按任务单对 `insteadOf` 改写后的地址去除整个 userinfo，保留 scp 写法中的 `git@`，本地路径和 `file://` 原样返回。Rust 类型在读取旧服务端响应时将缺失的 `remoteUrls` 解码为空数组，新服务端始终输出该字段。没有需主控决定的事项。
- 先在 HTTP 测试中确认缺少字段和能力名的断言失败，再验证三条针对测试通过。用例覆盖 fetch 与 push 地址不同、直接或改写引入的假令牌均不出现在响应中、SSH 的两种写法、本地路径、`file://`、空数组，以及某一项读取失败后其余项照常返回。
- 两个 crate 各跑一次 nextest，`canter-server` 509 项通过、5 项跳过，`canter-protocol` 62 项通过，含生成物逐字节比对。`cargo clippy --all-targets -- -D warnings`、`cargo fmt --check`、`git diff --check` 均通过。按任务范围未跑全工作区测试，真实模型调用 0 次，未合并或推送。
- 测试夹具踩过一个坑。只有 `pushurl` 的 remote 通过 `git -c` 配置时读 fetch 地址会报错，写入仓库配置后 Git 却会成功返回 remote 名本身。测试改为列出名字后从临时仓库删除一个 remote，由真实的 `git remote get-url` 返回错误，稳定覆盖单项为 null 的情况。

## 返工记录

按交叉审查第 1 条修正了 `<helper>::<地址>` 的脱敏。服务端对 Git 完成 `insteadOf` 改写后的地址识别并保留 helper 前缀，对内层地址沿用原有规则。`<helper>::git@host:repo` 原样返回。协议 README 已补充这条规则。

上游查询的 HTTP 测试表新增一项带假令牌的 `https::https://` 地址。修正前响应全文的假令牌断言失败，修正后该断言和完整地址比对均通过。本轮只跑了这条针对测试及 `cargo clippy --all-targets -- -D warnings`、`cargo fmt --check`、`git diff --check`，均通过。

## 主控审查

- 首轮看 diff：只动了上游查询、协议类型和生成物、能力列表、README，「不要做」里的一件没做；`canter-server`、`canter-protocol` 重跑 571 项通过、5 项跳过，和开发报的一致。
- 交叉审查（canter/review-p2-319-1，Claude Code opus[1m] xhigh）必须改 1 条：`<transport>::<地址>` 写法令牌原样返回，属于令牌进回答，交回返工；`963da16` 修好，复核「可以合并」。其余 3 条「可以不改」不采纳：起进程失败也回 null 无害；remote 多时多起进程，几百个才会碰 5 秒；用户级 `~/.gitconfig` 的 `insteadOf` 不算（沿用环境加固，README 已写），转告 rein。
- 主控自己记的两种少见写法（authority 后直接跟 `?`、scp 写法带密码）经交叉审查查证不漏，不另开。
- 合并前全套：`cargo nextest run --all-targets` 2279 项通过、50 项跳过；`cargo test --doc --workspace` 无失败。
- 结果：返工 1 次
