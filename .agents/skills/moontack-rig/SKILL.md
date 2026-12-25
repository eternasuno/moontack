---
name: moontack-rig
description: Moontack 的开发方案与锁定版本（ba13f96）的 rig 文档。规划或实现 Moontack 功能，修改 crates/ 下的插件，搭建 .lab 环境，配置 RIG_HOME，构建、调试或升级 rig 时使用。
---

# Moontack 开发

只写插件，不改 `.lab/rig` 里的源码。完成 [plan.md](plan.md) 里的事项或改变其中的行为时，同步更新它。

`rig/` 下是 rig 提交 `ba13f96`（0.48.0-rc.3）的文档原样副本，不要修改。只读与当前任务相关的文件。

| 何时读 | 文件 |
| --- | --- |
| 确认范围、架构、Lua API、环境搭建、开发计划和已知限制 | [plan.md](plan.md) |
| 编写 rig 插件：工具、命令、系统、阶段 | [PLUGINS.md](rig/crates/rig-harness/PLUGINS.md) |
| 开关或安装插件，写 `settings.toml` | [plugins.md](rig/docs/agent/plugins.md) |
| 构建、重载、`--safe`、构建失败 | [builds.md](rig/docs/agent/builds.md) |
| 安装和总览 | [agent.md](rig/docs/agent.md) |
| 默认工具、确认、子 agent | [tools.md](rig/docs/agent/tools.md) |
| 选择模型、登录 | [models.md](rig/docs/agent/models.md) |
| 无界面运行、脚本驱动 | [scripting.md](rig/docs/agent/scripting.md) |
| `RIG_HOME` 里的文件 | [files.md](rig/docs/agent/files.md) |
| 系统提示词、压缩、重试 | [context.md](rig/docs/agent/context.md) |
| 会话保存、恢复、分叉 | [sessions.md](rig/docs/agent/sessions.md) |
| 终端界面 | [terminal.md](rig/docs/agent/terminal.md) |
| 多 agent 标签页和面板 | [multiplexer.md](rig/docs/agent/multiplexer.md) |

文档没写清楚或与行为不符时，以同一提交的源码为准。文档里指向 `plugins/`、`MIGRATING.md` 等未复制文件的链接，到 `.lab/rig` 里查；插件示例在 `.lab/rig/corpus/`。
