# 任务：撤销带预期状态，status 路径无歧义

2026-12-06，canter/main 交给 canter/dev-p2-318（Codex，gpt-6.2-astra / xhigh）。
路由：碰要害 / 交叉审查要 / 影响面：碰要害（路由：重（置信 0.31）、要、碰要害）
依据：rein 需求第 23 条（rein 仓库 `docs/canter需求.md`，rein P3-83 交叉审查）。在 P2-316 的 `POST /discard` 加可选的预期状态；`GET /status` 和撤销回答里，会话目录下字面叫 `~` 的子目录写成 `./~/…`。不改其他接口和行为。
类型：功能变更
执行：派出
提示：围绕已确认的使用目标完成变更，优先沿用现有机制。
你是被委派的 agent：照本文件做，不要再开别的 agent。

## 用户原话

- 用户 12-6（经 rein 主控）：「送吧」；照旧「只加可选字段、不改现有行为，爆炸半径要小」。
- rein 转来的需求要点（rein `docs/canter需求.md` 第 23 节，字段名、写法由 canter 定）：① `POST /discard` 的每个路径可以带上客户端看到的 git 两个字母，执行时这个文件的状态和预期不一样就整批不动、返回能认出来的 `reason`（比如 `changed`），不带时照现在。② `GET /status` 把会话目录下字面叫 `~` 的子目录写成 `./~/…`，让写接口不会把它当成 HOME 展开。做完在 README 写清楚。
- 为什么（rein 12-6）：用户看撤销确认框时 agent 可能还在改同一个文件，确认时是 `??`（会挪进回收处），按下时可能已是 ` M`（会被恢复到 HEAD），结果和用户同意的不一样；rein 确认后重读一次 status，但重读到 canter 执行之间还有空档，只有 canter 执行时核对才能补上。`display_path` 把字面 `~` 目录显示成 `~/…`，写接口却把 `~/` 展开成会话 HOME，HOME 本身是工作树时两种解释指向不同文件。都很少碰到，不急。

## 先读

- `CLAUDE.md`（仓库根）的「规矩」。
- `crates/canter-protocol/README.md`「会话工作区只读查询（P2-299）」里 `/status` 一行和「会话工作区 git 写操作（P2-316）」。
- `crates/canter-server/src/workspace/write/discard.rs`、`write/mod.rs`（`Repo::paths`、串行锁、错误体）；`crates/canter-server/src/workspace/git.rs` 的 `status`（`--porcelain=v1 --untracked-files=all --no-renames`）；`workspace/mod.rs` 的 `display_path`。
- `crates/canter-protocol/src/workspace_git.rs` 的 `WorkspaceDiscardParams`、`WorkspaceGitReason`。

## 在哪里干活

- worktree：`../canter-worktrees/p2-318`，分支 `p2-318`（已从 main 建好）。
- 编译目录：命令前加 `CARGO_TARGET_DIR=$HOME/Developer/personal_projs/canter-worktrees/.target/p2-318`。
- 测试照 P2-316 的工作区 git 测试，用临时 HOME、`CANTER_HOME` 和仓库，不碰用户真实的目录、配置和凭证。

## 要做的

1. **撤销带预期状态**：
   - `WorkspaceDiscardParams` 加可选的 `expect`：字符串数组，和 `paths` 一一对应，每项是客户端在 `GET /status` 里看到的那两个字母（比如 `"??"`、`" M"`、`"A "`）。`paths` 的类型不变。省略 `expect` 时行为和现在完全一样。
   - 给了 `expect`：长度和 `paths` 不一样、某项不是两个字符 → 400 `invalid_request`。
   - 核对在拿到同仓库写锁之后、动任何东西之前做：按和 `GET /status` 同样的口径（`--porcelain=v1 --untracked-files=all --no-renames`）取每个路径当前的两个字母，有一个和预期不同（含现在已干净、没有条目）就整批不动，回 409 `conflict`，`reason: "changed"`，message 写明第一个不一致的路径和现在的状态（英文）。
   - 核对和执行之间仍可能有毫秒级空档（agent 不拿 canter 的锁），README 照实写。
   - `WorkspaceGitReason` 加 `changed`。
2. **status 路径无歧义**：`display_path` 的结果相对会话 cwd、且第一段正好是 `~` 时，前面加 `./`（`~/x` → `./~/x`）。只改这一种；HOME 下、cwd 外的路径照旧写 `~/…`，`~foo` 这种不动。
   - 这会让 `GET /status` 的 `entries` 和 `POST /discard` 回答里 `trashed[].path` 在这一种情况下变成 `./~/…`，终端显示同样变化；其余输出逐字不变。
   - 写接口收到 `./~/…` 按相对 cwd 解析（现在应该已经是这样，测一下）。
3. **协议类型和文档**：生成物跟着更新。协议 README：P2-316 一节写 `expect`、`changed` 和空档；P2-299 一节 `/status` 那行写明字面 `~` 目录写成 `./~/…`、写接口原样收。DESIGN 不用改。

## 怎么算做完

- rein 要的：`POST /discard` 每个路径可带客户端看到的两个字母，执行时状态不一样就整批不动、回 `reason: changed`，不带时照现在；`GET /status` 把会话目录下字面叫 `~` 的子目录写成 `./~/…`，写接口不会当成 HOME；README 写清楚。
- 其他接口、响应、错误格式、协议版本不变；不带 `expect` 的撤销行为不变；`display_path` 只改字面 `~` 这一种。
- 验证只做这些（针对测试含边角用例，再跑相关 crate 的测试一次）：
  - 针对这件活的测试：`expect` 一致时照常撤销；`??` 预期但现在是 ` M`（提交后再改）时整批不动、回 `changed`、文件和回收处都没变；预期了但现在干净；长度不一致、格式不对 400；不带 `expect` 照旧。cwd 下有字面 `~` 目录时 `/status` 回 `./~/…`，把它原样传给 stage、discard 动的是 cwd 下那个文件、不是 HOME 里的；HOME 下 cwd 外的路径照旧 `~/…`。
  - `cargo nextest run -p canter-server`、`cargo nextest run -p canter-protocol`；
  - `cargo clippy --all-targets -- -D warnings`、`cargo fmt --check`、`git diff --check`；
  - 不跑全套。觉得不够，在回复里说，不要自己加。

## 不要做

- 不改 `paths` 的类型，不给 stage、unstage、commit、push 加预期状态，不改 discard 的其他行为。
- 不改其他接口和响应，不加新的 `ErrorCode`，不改现有错误体；不改 `git::command`、`run` 和现有查询的超时、环境。
- 不改终端代码、会话、事件、配置。
- 不针对某一家模型写特例。
- 不调真实的模型接口；测试不碰用户的 `~/.canter`、真实 HOME、真实的 git 配置和凭证。
- 不要按项目名或路径批量杀进程（`pkill -f canter` 这类）：主控和别的 agent 的进程命令行里都带着项目名和工作目录，一条命令能把它们全杀掉。停自己起的服务用起的时候记下的 PID。
- 碰到要拿主意的事（比如终端别处也靠 `~/` 开头判断路径），停下来，在回复里写清问题、可选办法和你的建议，然后结束这一轮，等主控回复再接着做；不在自己窗口里问用户，不开着命令等，不要自己换别的办法。主控的决定写进完成记录。
- 不合并到 main，不推送。只在 `p2-318` 上提交。

## 做完

在本文件末尾追加「## 完成记录」（在你的分支里提交）：做了什么、验证了什么、拿主意的地方、没做的事、踩过的坑，各几句话。踩过的坑指试了不行、换了办法的，工具或环境的行为和预想不一样的；没有就写「没有」，不要凑。回复里只写这几样，加上有没有要主控决定的事。命令都在前台跑完，全部做完后，回复最后一行写 DONE。

## 完成记录

- `POST /discard` 支持按路径传入 `expect`。取得工作树写锁后，按请求顺序核对所选路径的 Git 状态。首个不匹配使整批返回 409 `conflict`、`reason: "changed"`，英文消息给出路径和当前状态。省略字段走原有撤销流程。
- `GET /status` 和撤销响应的 `trashed[].path` 将 cwd 下首段字面名为 `~` 的路径写成 `./~` 或 `./~/…`。协议 README、JSON Schema 和 TypeScript 类型已同步。README 说明了核对后其他进程仍可能改动文件的短暂空档。
- HTTP 回归测试先复现了旧版拒绝 `expect`、两个同名文件都显示成 `~/same`。修改后，6 项针对性测试通过，覆盖状态相符、从 `??` 变成 ` M`、已干净、参数格式及省略字段，并验证把 status 路径原样传给 stage、discard 后两个文件各自的内容和状态。
- `cargo nextest run -p canter-server` 通过 505 项，按默认配置跳过 5 项。`cargo nextest run -p canter-protocol` 通过 62 项，含生成物逐字节比对。`cargo clippy --all-targets -- -D warnings`、`cargo fmt --check`、`git diff --check` 均通过。
- 实现取舍是复用 status 的只读 Git 环境和过滤器设置，一次读取所选路径。显式 `expect: null` 按参数格式错误处理。同一路径出现多条状态时，任一条与预期不同就返回 `changed`。
- 按任务范围只在 `p2-318` 提交。未跑工作区全套测试，未调用真实模型，未合并或推送。踩过的坑没有，无需主控决定。

## 追加和返工记录

- 按交叉审查第 1 条修正双状态核对。`git rm --cached` 后，同一路径同时有 `"D "` 和 `"??"` 两项，传任一项都返回 200，工作副本进入回收处，原路径恢复到 HEAD。传入其他状态时，409 `changed` 消息列出该路径的全部当前状态。按主控决定，消息仍使用相对仓库根的路径。
- 修复 rein 追加的改名撤销问题。改名目标的工作副本已删除、只剩暂存副本（`AD`）时，复用单独撤销 `AD` 的回收流程，在恢复两端前保存暂存内容并返回 `trashed` 位置。两个 HTTP 回归用例分别只选旧名、只选新名，都核实回收文件含改名后追加并暂存的那一行。
- `/v1/info.features` 新增 `workspaceDiscardExpect`，表示 discard 接受 `expect` 且 status 提供 `./~/…` 写法。协议 README 已同步三处行为，并说明旧版 discard 因 `deny_unknown_fields` 拒绝带 `expect` 的请求，返回 400。
- 修改前分别复现了双状态误报 409、改名两端均返回空 `trashed`、能力名缺失。修改后 8 项相关 HTTP 测试全部通过，含工作副本仍在的改名及单独撤销 `AD`。`cargo clippy --all-targets -- -D warnings`、`cargo fmt --check`、`git diff --check` 均通过。没有待主控决定的事项。

## 主控审查

- 看了 diff：`expect` 在拿到写锁后、动文件前核对，口径和 `/status` 相同（只读加固、`--untracked-files=all --no-renames`）；不带 `expect` 的路径逐字不变；`display_path` 只在相对 cwd 首段正好是 `~` 时写 `./~/`。
- 交叉审查（canter/review-p2-318，Claude Code opus[1m] xhigh，`docs/任务/P2-318-交叉审查.md`）：必须改 1 条（同一路径 `D ` 加 `??` 两行时带任一行都回 `changed`）。返工时并进 rein 追加的一件（用户 12-06「送吧」：改名配对撤销另一端是 `AD` 时暂存副本丢失，改成先存回收处并列进 `trashed`），主控另加能力名 `workspaceDiscardExpect`（旧服务端收到 `expect` 因 `deny_unknown_fields` 回 400，有能力名 rein 能先判断）。建议改第 2 条（`changed` 消息里的路径写法）不改，记 HANDOFF。返工 1 次，复核「可以合并」。
- 测试：分支上重跑 `canter-server` + `canter-protocol` 567 项通过、5 项跳过（返工前）；合并后 main 上第一次全套在 `canter-core::suggestions no_example_for_non_git_empty_git_disabled_or_timed_out_git` 失败一次（7 秒，P2-318 没动 canter-core），单跑一次通过，不中途停重跑全套 2278 项通过、50 项跳过，文档测试通过。
- 结果：返工 1 次
