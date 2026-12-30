# HANDOFF

照着执行的事实。设计和理由看 `docs/DESIGN.md`，每件活的经过看 `docs/任务/`。12-23 精简过一次：以前的逐次安装记录和早期审查的小意见删掉了，要查看 `git show db1de86:HANDOFF.md`。

## 装的哪一版、怎么退回

Mac 12-27 起是 `998b8eb`（P2-343 会话记录里的步骤写进公开约定，`--session-file` 加 `transcriptPath`），上一版 `b7fee31`（P2-341 `canter balance`）；5090、gcp 12-28 起是 `4029925`（程序和 Mac 的 `998b8eb` 一样，后面只改了文档），上一版 `a6056eb`（P2-339 定时任务存盘、P2-340 `/retry`）。升级用 `canter upgrade`，退回用 `canter rollback`；备份在各机器的 `~/.canter/backups/`，留最近 5 份。不要用 `cargo install` 代替升级（不留备份）。

- Mac：在本仓库里 `canter upgrade`。服务端由 `canter service install` 装的登录服务起。12-10 有一次装好程序后卡在替换服务端半小时，没查出在等什么，停掉后 `canter upgrade --now` 换上。
  - 远程 `5090` → `http://127.0.0.1:8791/`，隧道是 launchd 用户代理 `~/Library/LaunchAgents/local.canter-tunnel.5090.plist`（经中转机，登录自起、断了重连），日志 `~/Library/Logs/canter-tunnel-5090.log`。停用：`launchctl bootout gui/$(id -u)/local.canter-tunnel.5090`。
  - 远程 `gcp` → `http://127.0.0.1:8792/`（令牌在 gcp-canter-dev 上发，客户端名 `mac`），隧道 `local.canter-tunnel.gcp.plist`（直连 `gcp-canter-dev`），日志 `~/Library/Logs/canter-tunnel-gcp.log`。停用：`launchctl bootout gui/$(id -u)/local.canter-tunnel.gcp`、`canter remote remove gcp`，GCP 上 `canter remote token remove mac`。
- 5090（`my-5090d-host`）：源码 `~/canter-linux/canter`（GitHub 克隆），程序 `~/.cargo/bin/canter`。升级：`git pull` 再 `canter upgrade`；连不上 GitHub 时从 Mac 打 git bundle 经 SSH 传过去再 `git pull` bundle。
  - 服务端归 systemd 用户服务 `canter-server.service` 管，去中转机的隧道是 `canter-relay-tunnel.service`（断了 10 秒重连），linger 开着。停用：`systemctl --user disable --now canter-relay-tunnel canter-server`。
  - `config.json` 有 `"remote": {"listen": ["127.0.0.1:8790"]}`，令牌 `mac` 一个；模型只有 deepseek 一家，含 key（用户同意）。
  - 评测留下的东西还在：测试 HOME `~/canter-linux/accept-home`（里面另有一份同样的 key）、`~/canter-linux/p2-274-*`、89 个题目镜像。P2-274 已关，删不删要问用户。
- gcp-canter-dev（GCP 上跑 canter 的开发机，不是中转机 `gcp-relay`；2 核 4 GB）：源码 `~/src/canter`，程序 `~/.cargo/bin/canter`，服务端同样归 `canter-server.service` 管。升级：先 `export PATH=$HOME/.cargo/bin:$PATH`（非交互 SSH 没有 cargo，否则报 `cannot inspect the canter repository`），`git pull` 再 `canter upgrade`；编译约 25 到 30 分钟，放后台等它完，别设几分钟的限时，先 `cargo build` 预编没省多少。
- 5090 和 GCP 升级完都要交回 systemd（P2-304 做完前）：按升级输出里「Server ready (pid …)」的 PID 停掉升级起的服务端，再 `systemctl --user start canter-server`。PID 取错、旧的没停掉会触发重启频率保护，`systemctl --user reset-failed canter-server` 后再起。
- 升级卡在「Waiting for running turns to finish」：有会话的一轮没结束（比如开着后台 `http.server`）。能打断时先 `systemctl --user stop canter-server` 再 `canter upgrade`。
- 退回到老版本前注意：退到 `07545fd` 之前，先删掉只跑一次的定时任务（旧版读不出含 once 的任务文件）；退到 P2-330、P2-332 之前，聊天和 Work 会话会变成普通写代码会话，回到新版种类还在。退到 P2-346 之前，定时聊天任务每次运行都会因目录为空失败；旧版重写任务文件会丢掉种类，回到新版要删了重建。

## 机器和环境

- 参考源码只读克隆在 `/tmp/r49-src/`：`codex`（`rust-v0.163.0`）、`pi`（`v1.4.0`）、`opencode`（`v2.1.3`）。`/tmp` 重启会清空，丢了照这三个标签重新 `git clone --depth 1 --branch <标签>`（地址见调研报告「本地读的源码」）。
- 编译目录：`../canter-worktrees/.target/<子目录>`，主仓库用 `main`。cargo 不删旧的测试程序，`main` 会越攒越大：11-05 攒到 81G（30 万个文件），用户发现硬盘掉得快，主控 `cargo clean` 清掉（腾出 86G），连同 10-31 审查 P2-173 没清的两个 `review-p2-173-*` 目录（5.8G）。之后每件活收尾时看一眼 `du -sh ../canter-worktrees/.target/main`，超过 20G 就 `cargo clean`（只是缓存，下次编译慢一点）。
- 测试用 cargo-nextest（10-26 用 Homebrew 装的 0.9.149，`/opt/homebrew/bin/cargo-nextest`）。
- 开 agent：`corral start` 单独一条运行，前后不用 `&&`、`;`、`|` 接别的命令，一次只开一个；建 worktree、`corral wait`、取结果都另起一条（用户的放行规则 `Bash(corral start:*)` 只认单独的 `corral start`，串起来会被自动权限检查以「Create Unsafe Agents」拦下；corral-dispatch 技能第 4 节，ranch f4a9a29，10-28）。单独一条仍被拦，再把命令给用户用 `!` 运行。
- 远程连接试用用的中转 VPS（P2-297「中转 VPS 调研」，11-16 用户和主控一起在网页上开）：
  - GCP 项目 `canter-relay`，虚拟机 `relay-usw1`：us-west1（Oregon），e2-micro，Debian 13，10 GB 标准盘，不装 Ops Agent，没有服务账号，静态外网 IP（Premium）。IP 不写进仓库（用户 11-16：「IP 不写进仓库」），看 GCP 控制台或 Mac 的 `~/.ssh/config`。
  - 登录用户 `firegnu`，只认密钥：Mac 用 `~/.ssh/gcp-canter-relay`，别名 `ssh gcp-relay`；5090 用它自己的 `~/.ssh/gcp-canter-relay`，别名也是 `ssh gcp-relay`（不设口令，给以后 `ssh -R` 隧道后台自动连）。两把公钥都在 VPS 的 `~/.ssh/authorized_keys`，Mac 那把另在实例的 SSH 元数据里。
  - Mac（Shadowrocket）和 5090（v2rayN / sing-box）去 VPS 都经代理，所以 ping 只有零点几毫秒，是假的；5090 经代理一次完整 SSH 登录约 2.2 秒。直连没测，用户 11-16：「先走代理」。代理断了或换节点，隧道会断，要能自己重连。
  - 花钱：结算账号是 90 天免费试用账号，挂着试用的 $300 和 Google Developer Program 每月 $40（Ultra 5x）；预算 `net-spend-1usd` 按扣掉额度后的净花费、到 $1 发邮件。**2027-02-14 前要在控制台激活完整账号**，否则试用结束时结算账号停用、VPS 停掉，$40 也用不了；激活后超出额度的部分从卡里扣。

## 还没派的

12-23 清过一遍，关掉 25 件，只留这 6 件。以后有想法了再加，不提前占号。

- P2-304 Linux 升级后服务端仍归 systemd 管：下一件。
- P2-148 续跑时断网久了接着重试：现在断网超过约 2.5 分钟长任务就停，还显示 active。
- P2-329 定时任务第三步：只做「每次在新 worktree 里跑」，等用户真常用定时任务再做。
- P2-305 远程端到端加密：暂不做；风险还在（令牌和内容在中转机上是明文）。
- P2-277 GitHub 发布：等用户觉得稳定了再做。
- P2-98 贴身助理：长期方向，方案在任务文件里。

## 已知没修的问题

只记会碰到的、会丢东西的和放宽安全的。各件审查没改的小意见看 `docs/任务/<编号>-交叉审查.md`。

会丢东西或停在半截（都要碰上崩溃、超时或少见操作）：

- 会话搬到另一台机器（P2-334～P2-336）：
  - 搬回来写盘途中进程崩溃，目录可能新旧各一半。Code 的备份在引用 `refs/canter/move-backup/<id>`，Work 的旧版本在文件夹里的 `.canter-move-*`，界面都不提示。
  - Work 的原文件夹改名、挪走或删掉以后搬不回来（`workspaceChanged`）。
  - 对面没有这个仓库、克隆又失败时，只报 `Git could not complete the workspace operation.`，不说原因；会话收回原机器，不丢。
  - 带符号链接的 Work 文件夹（`.venv`、`node_modules/.bin`）整次拒绝搬，是有意的。
- 删 detached worktree（P2-317）时，只在它 HEAD 上的提交删后没有引用（用户 12-06 定先不补）；删除会连被忽略的文件（`.env`）一起删。
- 建 worktree 途中被超时或断开杀掉，会留下 locked 的半截 worktree，要回终端 unlock、`remove --force`。
- `/rewind` 只退 canter 自己的 `write`、`edit`、`apply_patch`，shell 和 MCP 改的不退。

长任务和花费：

- 目标续跑：服务端重启或请求最终失败后，目标仍显示 active，其实已停；发一句话或 `/goal resume` 才接着做（P2-148）。
- 用订阅跑 `/goal` 时美元预算算不到订阅的请求，拦不住原地打转。
- 自动审查档转给人的批准会一直等，没人在就停在那里。
- `canter exec` 因客户端出错退出（比如 `| head -n 1`）时，服务端那一轮会接着跑、接着花钱；开终端按 Esc 打断。
- 没有终端连着时，一轮结束仍会发一次「下一句建议」请求。
- 压缩线设到约 4 万以下时，压缩后带回的文件会让它反复压缩。
- 长程护栏会把输出一直不变的合法轮询（`sleep 30; tail log`）在第 5 次停下；发一句就能继续。

安全边界：

- 沙箱只挡 `~/.ssh`、`~/.aws`、`~/.gnupg` 和状态目录，别处的凭证（`~/.cargo/credentials.toml`、`~/.npmrc`、`~/.netrc`、`~/.config/gh/hosts.yml`、`~/.docker/config.json`、`~/.git-credentials`）可读，「全部允许」下能联网带出。
- Linux 沙箱里能连 HOME 里 Docker Desktop、1Password 的 socket。
- 「全部允许」下的 rm 检查只管关键路径本身，家目录下的文件夹和兄弟项目照旧直接删（用户 10-30：「暂时这样」）；`bash -c "rm -rf $DIR"` 这类不查。
- 禁止规则只看每段命令开头，`X=1 cargo publish`、`timeout 600 cargo publish`、`bash -c "…"` 认不出。
- `read` 读 PDF 时起的 `pdftoppm` 在沙箱外跑。
- 按 `write|edit` 配的 PreToolUse 钩子拦不到 `apply_patch`，要另加 matcher，也拿不到补丁内容。

远程和 Linux：

- 5090 的隧道断线后偶尔几分钟挂不上（11-18 碰到一次，约 7 分钟，`remote port forwarding failed for listen port 8790`），之后自己恢复。推测是中转机上旧连接半死占着端口，没查清；再碰到先把中转机 sshd 日志级别调高（经过见 P2-302）。
- 会话文件下载把整份读进内存，几个同时下各占最多 100 MiB，GCP 只有 4 GB。
- 按内容搜在几万个文件的仓库里可能 5 秒搜不完，回 `incomplete: true`。
- 开发服务器在 Linux 沙箱里可能起不来：netlink 被挡，node 的 `os.networkInterfaces()` 报错。改法是放宽限制，要先问用户。
- Linux 沙箱里 cwd 是 HOME 时，每条命令多十几秒（整棵树找 `.git`）。

ChatGPT 订阅：

- 登录失效后，目录里的模型从 `/model` 整个消失，只剩配置里手写的，界面不说原因；`canter auth login chatgpt` 后恢复。取目录失败的原因也不进日志。
- 换另一个 ChatGPT 账号登录会报 `IdentityMismatch`，要手动删 `~/.canter/auth/chatgpt/` 里的文件。

MCP 和钩子：

- MCP 进程整个服务端只起一份，所有会话共用一个浏览器；Playwright 只许写 `~/.canter` 下，截图存到项目目录会被拒，都堆在 `~/.canter/.playwright-mcp`。根治要每个会话一份 MCP 进程，用户 12-11 同意先不做。
- 连 GitLab 的 MCP OAuth 没验证过：发现授权服务器不读 401 里的 `resource_metadata`，也不跟随重定向。报「cannot discover MCP authorization server」先查这里。
- `config.json`、`rules.json` 是软链接时，`mcp add/remove`、一键放行、`/permissions` 删除会把链接换成普通文件。
- 钩子里用 `&` 放后台的子进程会随钩子退出被杀掉。
- 配了 UserPromptSubmit 钩子时，`corral send` 给空闲的 canter 送话会报 `not_delivered`，其实送到了；问题在 ranch 的 corral。

定时任务：

- 在写代码的终端里从 `/schedules` 打开一次定时聊天（P2-346）后，这个终端就成了聊天：`/schedules` 打不开，`/resume` 只列聊天，`/new` 开的也是聊天，要退出重开。读代码得出，没实测；要修，让 `/schedules` 在聊天里也能打开就够。

启动：

- stdin 被重定向时（`canter < /dev/null`、`… | canter`），macOS 上启动就卡住，空屏、CPU 100%，只能从外面杀。
- 加过的目录被删掉以后，这个会话的模型命令都报 `Could not start sandbox: No such file or directory`，不说是哪个目录。

测试：

- 关掉的：`canter-core` 的 `tests/lsp.rs` 22 项和服务端几项 LSP 测试（用户不用 LSP，P2-146 已关、不修）；`canter-tools` 的 `rss_limits_stop_busy_process_trees_and_require_explicit_retry`（计时不稳）。
- 全套高负载时偶发失败、单跑都过的：`canter::discovery` 几项、`canter::deployment` 两项（报 `cannot connect to the registered server`）、`canter-model::streaming cancellation_interrupts_retry_after_and_local_backoff`、`canter-core::suggestions no_example_for_non_git_empty_git_disabled_or_timed_out_git`。单跑一遍，过了就当负载。
- 在 canter 派的 agent 里跑 `canter-tools::guardian concurrent_commands_do_not_inherit_each_others_pipes` 会失败（spawn 报 NotFound），普通终端通过，不是改动引入的。
