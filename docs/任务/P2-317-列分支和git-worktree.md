# 任务：按路径列分支，建、列、删 git worktree

2026-12-06，canter/main 交给 canter/dev-p2-317（Codex，gpt-6.2-astra / xhigh）。
路由：碰要害 / 交叉审查要 / 影响面：碰要害（路由：重（置信 0.86）、要、碰要害）
依据：rein 需求第 22 条（rein 仓库 `docs/canter需求.md`，rein P3-82）。加一组按路径问、不挂在会话下的 git 接口和一个新能力名；不改现有任何接口、响应、错误格式、协议版本和沙箱。
类型：功能变更
执行：派出
提示：围绕已确认的使用目标完成变更，优先沿用现有机制。
你是被委派的 agent：照本文件做，不要再开别的 agent。

## 用户原话

- 用户 12-6（经 rein 主控）：「送第 22 条」；第 21 条时的要求同样适用：「要评估没有大的爆炸半径（我理解这也是只是增加接口而不是修改现有接口）」。
- rein 转来的需求要点（rein `docs/canter需求.md` 第 22 节，能力名、路径、字段由 canter 定）：新会话页选目录时会话还没建，所以这组和 `/v1/directories` 一样按路径问。列分支（标出被别的 worktree 占着的，只读本机引用、不 fetch）；列 worktree（路径、分支、head、是不是主仓库、locked、prunable、有没有没提交的改动或新文件）；建 worktree（新分支，或检出一个已有、没被占的分支；位置可省略由 canter 定默认并写进 README；分支已存在、已被别处检出、位置已存在、不是 git 仓库时拒绝并带能认出来的 `reason`）；删 worktree（不强删：主仓库、有改动、还有没关的 canter 会话开在里面都拒绝；顺手删分支只用 `git branch -d`，没合并时 worktree 照删、分支留着，回答里说为什么）。认证、git 环境加固、空 stdin、不弹凭证提示、超时、同一仓库写操作串行、失败带 git 原输出，都照第 21 条（P2-316）。不发模型请求、不产生会话事件、不进模型上下文、不走批准。不要 fetch、pull、在主仓库切分支、强删 worktree 或分支、改历史、跑 setup 脚本。
- 为什么（rein 用户 12-6）：rein P3-82 新会话页可以「在当前目录」或「开一个新 worktree」，会话开在那个 worktree 里，用完能清理；本机、远程走同一套。

## 先读

- `CLAUDE.md`（仓库根）的「规矩」。
- `crates/canter-protocol/README.md`「列目录（P2-312）」「新建一层空目录（P2-313）」（按路径问的写法、`~/` 展开、错误表）和「会话工作区 git 写操作（P2-316）」（错误体 `WorkspaceGitError`、`reason`、执行环境、串行、超时）。
- `crates/canter-server/src/directories.rs`：按路径问的接口怎么写。
- `crates/canter-server/src/workspace/write/`：P2-316 写操作的执行入口（`command`、`process::capture` 的进程组和超时）、串行锁、错误体。
- `crates/canter-server/src/workspace/git.rs` 的 `git::command`：只读查询的加固执行。
- `docs/DESIGN.md` 第 8 条工作区查询那几行、第 14 条（不交 env 时服务端用的默认会话环境）。

## 在哪里干活

- worktree：`../canter-worktrees/p2-317`，分支 `p2-317`（已从 main 建好）。
- 编译目录：命令前加 `CARGO_TARGET_DIR=$HOME/Developer/personal_projs/canter-worktrees/.target/p2-317`。
- 测试用临时目录当 HOME、`CANTER_HOME` 和仓库，不读用户真实的目录、配置和凭证。

## 要做的

1. **能力名和路径**：`/v1/info.features` 加 `gitWorktrees`。认证沿用现有的，不需要会话 ID。
   - `GET /v1/git/branches?path=<仓库里的目录>`
   - `GET /v1/git/worktrees?path=<仓库里的目录>`
   - `POST /v1/git/worktrees`（建）
   - `POST /v1/git/worktrees/remove`（删）
   - `path`、`location` 的写法照列目录：绝对路径或 `~/` 按 `/v1/info.home` 展开，其余拒绝 `path must be absolute`。不在 git 仓库里 → `invalid_request` `not a git repository`。
2. **执行环境**：没有会话，用服务端给不交 env 的新会话用的默认会话环境（DESIGN 第 14 条）。
   - 两个 GET 只读，用现有 `git::command`（只调用，不改它）。
   - 建、删（含 `git branch -d`）照 P2-316 写操作的执行入口：完整环境、用户 git 配置和钩子照跑、空 stdin、不带控制终端、不等输入，超时或客户端断开按进程组杀。canter 自己不跑任何 setup 脚本。
   - 可以把 P2-316 写操作里的执行入口、进程组、错误体挪成两边共用，但不能改 P2-316 接口的行为；现有 `git::command`、`run`、现有查询超时一行不改。要改共用的只读代码或现有接口行为的，停下来问主控。
3. **列分支**：回 `{repository, current, base, branches, truncated}`。
   - `repository` 是主仓库那份 worktree 的根目录；`current` 是 `path` 所在 worktree 检出的分支，detached 为 null。
   - `base` 是 `refs/remotes/origin/HEAD` 指向的名字（比如 `origin/main`），没有就 null。只读本机引用，不 fetch。
   - `branches` 只列本地分支：`{name, upstream, worktree}`，`upstream` 为上游短名或 null，`worktree` 为正检出这个分支的 worktree 路径或 null。按最近提交时间从新到旧，最多 1000 个，超了 `truncated: true`。
4. **列 worktree**：回 `{repository, worktrees: [{path, branch, head, main, locked, prunable, dirty}]}`。
   - `branch` detached 为 null；`head` 7 位，unborn 为 null；`main` 是不是主仓库那份。
   - `dirty`：有没提交的改动或没被忽略的新文件为 true；目录已不存在、数不出来或超出时间预算时为 null。
   - 整次 5 秒左右上限，单个 worktree 查不完就给 null，不让整个请求失败。
5. **建 worktree**：body `{path, branch, create, base, location}`。
   - `create` 默认 true：`git worktree add --no-track -b <branch> <location> <base>`，`base` 省略时用 `path` 所在 worktree 的 HEAD。必须 `--no-track`：带了上游 `origin/main` 的新分支，P2-316 推送会因去向不同拒绝；不带上游时 rein 走 `setUpstream` 发布分支。
   - `create: false`：检出已有本地分支，`git worktree add <location> <branch>`，`base` 给了就 `invalid_request`。
   - `branch` 必填，按 git 的分支名规则校验（`check-ref-format --branch`）。
   - `location` 省略时默认 `<主仓库父目录>/<主仓库目录名>-worktrees/<分支名，/ 换成 ->`；给了必须是绝对路径或 `~/`。位置已存在（文件或目录，空目录也算）拒绝。
   - 回 `{path, branch}`，`path` 是建好的 worktree 绝对路径，可直接填新会话的 `cwd`。
   - 拒绝时的 `reason`：`branchExists`（要新建但已存在）、`branchNotFound`（`create: false` 但没有）、`branchInUse`（已被别的 worktree 检出）、`locationExists`。
6. **删 worktree**：body `{path, deleteBranch}`，`path` 是要删的 worktree 路径，`deleteBranch` 默认 false。
   - 拒绝（都不删）：主仓库那份（`mainWorktree`）；有没提交的改动或没被忽略的新文件（`dirty`）；git 标了 locked（`worktreeLocked`）；服务端当前打开着的会话里有 `cwd` 或 `additionalDirectories` 在这个 worktree 里（`inUse`）。只看打开着的会话；只存盘、没打开的会话不挡，README 写明。
   - 删用 `git worktree remove <path>`，不加 `--force`。
   - `deleteBranch: true` 且 worktree 删成功后，`git branch -d <分支>`；失败（比如没合并）时 worktree 照删，回答里写分支没删和 git 的原因。detached 的 worktree 没有分支可删。
   - 回 `{path, branch, branchDeleted, branchOutput}`：`branch` 是这个 worktree 原来检出的分支或 null，`branchDeleted` 是否删了分支，`branchOutput` 是删分支失败时 git 的输出，其余时候为 null。
7. **串行、超时、错误**：
   - 同一个仓库（按 git common dir）的建、删一个一个来，已有一个在跑就回 409 `conflict` `busy`；git 自己的锁被占也回 409 `conflict` `locked`。
   - 超时：两个 GET 5 秒，建 5 分钟（大仓库检出、LFS），删 60 秒。超时回 500 `internal` `timedOut`。
   - 错误体用 P2-316 的 `WorkspaceGitError`（`{code, message, reason, output}`），`reason` 增加第 5、6 条那几个值；`branchExists`、`branchInUse`、`locationExists`、`mainWorktree`、`dirty`、`worktreeLocked`、`inUse` 都是 409 `conflict`，`branchNotFound` 400 `invalid_request`。不加新的 `ErrorCode`，不改现有 `ErrorResponse`。
8. **协议类型**：参数、回答在 `canter-protocol` 定义类型、路由常量，生成物跟着更新。
9. **文档**：
   - 协议 README 另起一节「git 分支和 worktree（P2-317）」：能力名、接口表、路径规则、执行环境、默认位置、`--no-track` 和发布分支的关系、删除的拒绝条件（`inUse` 只看打开着的会话）、串行、超时、错误表和 `reason`。
   - 这一节写明：会话开在 linked worktree 里时，开着沙箱也能在里面 `git commit`（现有沙箱已经放行 worktree 自己的 gitdir 和主仓库的 common dir，`config`、`hooks` 等照旧锁着；两平台一样，`crates/canter-tools/tests/sandbox.rs` 里有测试），不用别的做法。
   - DESIGN 第 8 条工作区查询那几行后补一句：P2-317 为 rein 加按路径的 `gitWorktrees`，读用只读加固，建删照 P2-316 写操作的执行环境；不改沙箱。

## 怎么算做完

- rein 要的：按路径列分支（标出被别的 worktree 占着的，不 fetch）；列 worktree（含有没有没提交的改动）；建 worktree（新分支或检出已有分支，位置可省略、默认位置写进 README，分支已存在、已被检出、位置已存在、不是仓库时拒绝并带 `reason`）；删 worktree（主仓库、有改动、还有打开着的会话开在里面都拒绝，顺手删分支只用 `git branch -d`，没合并时分支留着并说明）；新能力名，README 写一节；认证、加固、超时、串行、错误带原输出照 P2-316；不发模型请求、不产生会话事件。
- 现有接口、响应、错误格式、协议版本、会话、事件、配置、沙箱都不变，终端不改，现有 `git::command` 和查询超时不改，P2-316 接口行为不变。
- 验证只做这些（针对测试含边角用例，再跑相关 crate 的测试一次）：
  - 针对这件活的测试：列分支（有 worktree 占着的分支、有 `origin/HEAD` 和没有、detached）；列 worktree（主仓库、linked、dirty 和干净、目录被删后 prunable）；建新分支（默认位置、指定位置、`base`，建出的分支没有上游）、检出已有分支、四种 `reason`、不是仓库；删 worktree 成功、`mainWorktree`、`dirty`（改动和新文件各一）、`inUse`（打开着的会话在里面）、`deleteBranch` 合并了删、没合并留着并有输出；同仓库并发 `busy`；不会卡住等输入；features 里有 `gitWorktrees`。
  - `cargo nextest run -p canter-server`、`cargo nextest run -p canter-protocol`；
  - `cargo clippy --all-targets -- -D warnings`、`cargo fmt --check`、`git diff --check`；
  - 不跑全套。觉得不够，在回复里说，不要自己加。

## 不要做

- 不 fetch、pull，不在主仓库切分支，不 `--force`、`-D`，不 `git worktree prune`，不改历史，不跑 setup 脚本，不加通用命令执行。
- 不改沙箱；不改现有接口和响应，不往 `/v1/directories` 或会话接口里加字段，不加新的 `ErrorCode`，不改现有错误体；不改 `git::command`、`run` 和现有查询的超时、环境；不改 P2-316 接口的行为。
- 不改终端、会话、事件、配置；不加配置开关。
- 不针对某一家模型写特例。
- 不调真实的模型接口；测试不碰用户的 `~/.canter`、真实 HOME、真实的 git 配置和凭证。
- 不要按项目名或路径批量杀进程（`pkill -f canter` 这类）：主控和别的 agent 的进程命令行里都带着项目名和工作目录，一条命令能把它们全杀掉。停自己起的服务用起的时候记下的 PID。
- 碰到要拿主意的事（比如必须改共用的只读 git 代码、默认会话环境在这一层拿不到、打开着的会话在这一层查不到），停下来，在回复里写清问题、可选办法和你的建议，然后结束这一轮，等主控回复再接着做；不在自己窗口里问用户，不开着命令等，不要自己换别的办法。主控的决定写进完成记录。
- 不合并到 main，不推送。只在 `p2-317` 上提交。

## 做完

在本文件末尾追加「## 完成记录」（在你的分支里提交）：做了什么、验证了什么、拿主意的地方、没做的事、踩过的坑，各几句话。踩过的坑指试了不行、换了办法的，工具或环境的行为和预想不一样的；没有就写「没有」，不要凑。回复里只写这几样，加上有没有要主控决定的事。命令都在前台跑完，全部做完后，回复最后一行写 DONE。

## 完成记录

- 新增 `gitWorktrees` 能力和四个按路径调用的 HTTP 接口。在新会话创建前即可列本地分支和 worktree、建新分支或检出空闲分支、删除 worktree 并可选地用 `git branch -d` 清理分支。更新了协议类型、路由常量、JSON Schema、TypeScript、协议 README 和 DESIGN 第 8 条。
- 查询复用只读 Git 加固，建删复用 P2-316 的 Git 命令入口、凭证提示设置、进程组和错误体。按物理 git common dir 串行建删，删除时检查打开会话的 cwd 和 additionalDirectories。影响面限于新增接口和能力声明，以及行为保持一致的环境和写操作辅助代码提取。
- 验证使用隔离 HOME、状态目录和临时 Git 仓库。先在缺少相应路由时看到 HTTP 断言失败，再验证成功路径和拒绝原因。服务端 crate 502 项通过、5 项跳过，协议 crate 62 项全部通过（含生成物一致性）。最终自查后重跑 8 项针对性 HTTP 测试全部通过，覆盖分支排序与截断、dirty、prunable、detached、unborn、无上游、已打开和已关闭的会话、分支保留、锁竞争、钩子 stdin 和控制终端。`cargo clippy --all-targets -- -D warnings`、`cargo fmt --check`、`git diff --check` 通过。
- 拿主意的地方：非仓库的机器可读原因定为 `notGitRepository`，同时保留约定的 message 和 Git 原始输出。单个 worktree 的 dirty 探查最多用 1 秒，整次仍按 5 秒预算。没有待主控决定的事项。
- 踩过的坑：Git 接受已经存在的空目录作为 worktree 位置，所以用排他创建预占目标目录。标签与远程引用同名时，直接去掉 `refs/remotes/` 会返回有歧义的 base，已改用 Git 自己给的短名并补了回归断言。
- 按派工范围只在 `p2-317` 提交。真实模型调用 0 次，未跑工作区全套测试，未合并或推送。

## 主控审查

- 看了 diff：P2-316 的布局校验、index 锁检查挪成共用函数，逐行一致，P2-316 接口行为不变；`resolve_environment` 原样抽出；`session_environment::for_test` 只影响测试；`git::command`、查询超时、沙箱、`ErrorCode`、`ErrorResponse` 没动，`WorkspaceGitReason` 只加值。删不强删、只 `branch -d`；建用 `--no-track` 且起点先解析成提交号；位置用排他建目录预占。
- 交叉审查（canter/review-p2-317，Claude Code opus[1m] xhigh，`docs/任务/P2-317-交叉审查.md`）：可以合并，必须改 0 条。建议改 3 条（删 detached worktree 会丢只在 HEAD 上的提交、建被中途杀掉留下 locked 半成品、删除连被忽略的文件一起删）按「只有必须改挡合并」不交回，主控在协议 README 写明三条、记进 HANDOFF，第 1 条要不要补列给用户。
- 测试：分支上重跑 `canter-server` + `canter-protocol` 564 项通过、5 项跳过；合并后 main 上全套 2272 项通过、50 项跳过，文档测试通过。
- 结果：一次过
