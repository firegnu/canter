# 任务：终端加 `/retry`，一轮失败后一步接着干

依据：rein 仓库 `docs/canter需求.md` 第 35 条。
执行：主控

## 用户原话

- 12-23（rein 主控转述）：「Retry这个我觉得还是要做，你要评估一下爆炸半径多大」
- 12-23（rein 主控转述）：「你直接送给canter，让他自己做，不用再派agent去做了。」

## 完成记录

- 做法：`/retry` 替用户发一条普通消息，文字固定 `Continue`，走现有的 `POST /v1/sessions/{id}/input`。只改 canter-tui，服务端、协议、会话记录没动。
- 条件：会话 `idle`、没有排队的消息、最后一轮 `status` 是 `failed`。本终端正在做交接、发图片或上传文件时也不发。
- 用不了时只提示，不发东西，`/retry` 留在输入框里：
  - 不空闲：`/retry works only when the session is idle`
  - 最后一轮没失败（包括用户自己中断的、还没有对话的）：`Nothing to retry: the last turn did not fail`
- 拿主意的地方：失败那行不加 `/retry` 提示。当场失败时屏幕上画的是 `✗ <原因>`，`✗ Turn failed: …` 只在重新打开会话时出现；这行又一直留在记录里，后面接着聊了提示就过时了。命令列表和 `/help` 里能看到 `/retry`。
- 知道、没处理：只看 `status`，所以 `/compact` 或 `/review` 失败后也能用，发的同样是 `Continue`，不是重跑那条命令。
- 验证：
  - 界面测试 `retry_sends_continue_only_after_a_failed_last_turn`：先失败后通过。
  - 端到端 `slash_retry_continues_after_a_failed_turn`：真实服务端加假模型，命令跑完后模型回复出错、这一轮失败，`/retry` 开了下一轮，模型收到了前面的命令结果和 `Continue`。没调真实模型。
- 合并前全套：`cargo nextest run --all-targets` 2443 项全过（50 跳过），doc、clippy、fmt、diff check 通过。
