# Moontack 开发方案

Moontack 是一个用 Lua 配置和扩展的终端 agent，基于 [rig](https://github.com/0xPlaygrounds/rig) 开发。

**已定方向**：只写插件，不 fork rig，不自己写内核。依据是 2026-12-25 的试验，见“试验结果”。

## 范围

| 处理 | 内容 |
| --- | --- |
| 沿用 rig | 终端界面、模型和登录、`read` / `edit` / `write` / `shell`、会话保存、上下文压缩 |
| 关闭 | skills、欢迎页、远程主机、流量记录、应用内更新 |
| 自己写 | `moontack-lua`（Lua 工具、命令、`run_lua`）、`custom-provider`（兼容 OpenAI 格式的接口） |
| 暂不做 | 事件钩子、Lua 界面 API、快捷键、插件审批和 hash、跨会话归纳 |

## 架构

```text
rig（不改源码）
  终端界面 ── 内核 rig-ecs ── 模型连接 ── custom-provider ── 兼容接口
                   │
             LuaPlugin（lib.rs）：注册工具和命令、标记确认、转发调用
                   │ channel
     ┌─────────────┴──────────────┐
插件 VM（常驻，独立线程）     run_lua VM（每次新建，跑完丢弃）
执行 init.lua 和 lua/*.lua     执行模型写的代码
     └──── 共用 host.rs：fs、sh、http、json，以及 require ────┘
```

- `LuaPlugin` 编译一次；增删 Lua 文件只需重启。
- 插件工具和命令共用一个 VM 线程，逐个执行。
- 命令是带 `Name` 和 `SlashCommand` 的实体，在 `Startup` 里注册。输出通过 `Notice` 显示，不进入模型上下文。

| 路径 | 内容 |
| --- | --- |
| `crates/moontack-lua/src/lib.rs` | Bevy 插件：注册、确认、命令输出 |
| `crates/moontack-lua/src/vm.rs` | VM 创建、插件线程、`agent.*`、`require`、超时 |
| `crates/moontack-lua/src/host.rs` | 注入函数 |
| `crates/custom-provider/` | 取自 rig 的 `corpus/base/src/custom_provider.rs`，升级 rig 时与上游对照 |
| `.lab/`（不进 git） | rig 源码、启动器、`RIG_HOME`、API key |

## Lua API

用户文件在 `RIG_HOME/init.lua` 和 `RIG_HOME/lua/`。`require("a.b")` 加载 `lua/a/b.lua`。

```lua
-- lua/rss.lua
local M = {}

function M.setup()
  agent.tool({
    name = "rss_unread",
    description = "获取未读 RSS 条目",
    parameters = {
      type = "object",
      properties = { limit = { type = "integer" } },
    },
    confirm = false,
    run = function(args)
      return http.get("https://example.com/unread?n=" .. (args.limit or 10))
    end,
  })

  agent.command("rss", "显示未读条目", function(text)
    return "..."
  end)
end

return M
```

```lua
-- init.lua
require("rss").setup()
```

| 函数 | 行为 |
| --- | --- |
| `agent.tool(spec)`、`agent.command(name, help, run)` | 只能在 `init.lua` 加载期间调用；`run_lua` 里没有 `agent` |
| `fs.read(path)`、`fs.write(path, content)` | 相对路径从项目目录算；不创建上级目录 |
| `sh(command)` | 返回 `{ stdout, stderr, code }`；非零退出不报错，超时会结束整个进程组 |
| `http.get(url)` | 返回正文；跟随重定向；非 2xx 报错 |
| `json.encode(value)`、`json.decode(text)` | JSON 的 null 变成 nil |

- **返回值**：字符串原样返回，nil 变成空字符串，其他值转成 JSON。
- **错误**：回调报错会作为工具结果返回给模型；`init.lua` 报错只显示提示，agent 照常启动。
- **超时**：加载、工具、命令、`run_lua` 每次最多 30 秒（`CALL_TIMEOUT`）。
- **确认**：`write`、`edit`、`shell`、`run_lua` 每次都要确认；插件工具只在 `confirm = true` 时确认。

## 搭建环境

需要 Rust 1.97.1 以上，支持 Linux 和 macOS。`crates/` 通过相对路径依赖 `.lab/rig`，所以第一次编译前要先检出 rig：

```bash
git clone https://github.com/0xPlaygrounds/rig .lab/rig
git -C .lab/rig checkout ba13f96
cargo install --locked --path .lab/rig --root .lab
export RIG_HOME="$PWD/.lab/home"
```

`.lab/home/settings.toml`，把 `<repo>` 换成仓库的绝对路径：

```toml
[plugins]
enable = ["rig_basics::approval::ApprovalPlugin"]
disable = [
  "rig_basics::skills::SkillsPlugin",
  "rig_basics::welcome::WelcomePlugin",
  "rig_basics::coding_tools::remote::RemoteHostsPlugin",
  "rig_traffic::TrafficPlugin",
  "rig_basics::reload::update::UpdatePlugin",
]

[[plugins.extra]]
crate = "custom-provider"
path = "<repo>/crates/custom-provider"
plugin = "custom_provider::CustomProviderPlugin"

[[plugins.extra]]
crate = "moontack-lua"
path = "<repo>/crates/moontack-lua"
plugin = "moontack_lua::LuaPlugin"

[model]
default = "lab/<model>"
```

`.lab/home/providers.toml`：

```toml
[[provider]]
name = "lab"
base_url = "https://gateway.example.com/v1"
api = "openai-chat"
key_command = "cat '<repo>/.lab/api-key'"
headers = { User-Agent = "rig/0.48.0-rc.3" }

[[provider.models]]
id = "<model>"
context_window = 200000
max_output = 8000
```

`.lab/home/.cargo/config.toml`。rig 给自己的每个 crate 单独设了 `opt-level = 1`，只写 `[profile.dev]` 盖不住，要逐个覆盖：

```toml
[profile.dev]
opt-level = 3
debug = false
strip = true

# rig-basics、rig-cassette、rig-core、rig-ecs、rig-harness、rig-harness-protocol、
# rig-http、rig-markdown、rig-memory、rig-reqwest、rig-tools、rig-tui、
# custom-provider、moontack-lua 各写一段：
[profile.dev.package.rig-core]
opt-level = 3
debug = false
```

```bash
cargo test -p moontack-lua     # 插件测试，不需要模型
.lab/bin/rig build             # 构建 agent，从头约 5 到 7 分钟
.lab/bin/rig                   # 启动；插件源码有改动时会先重新编译
.lab/bin/rig -p "/rss"         # 无界面运行
```

## 试验结果

rig 提交 `ba13f96`（0.48.0-rc.3），aarch64 Linux。

| 项目 | 标准 | 结果 |
| --- | --- | --- |
| 体积 | ≤ 100 MB | 通过：裁剪后 44.1 MB，加两个插件（不含 `run_lua`）46.6 MB |
| 空闲内存 | ≤ 100 MB | 通过：裁剪后静置 1 分钟 50.1 MB，含启动器；未与 Pi 对比 |
| 工具 | 连续 10 次正确，报错不退出 | 模拟模型下通过；真实模型发起的 6 次都正确，之后因免费模型限流中止 |
| 命令 | `/rss` 可运行，输出不进上下文 | 通过 |
| 死循环 | 超时终止，界面不卡 | 自动化测试中能超时终止；界面是否卡顿未测 |
| `run_lua` | 注入函数、超时、确认 | 14 项自动化测试通过；未在真实 rig 里运行 |
| 完整流程 | 加 Lua 插件只需重启 | 未测 |

## 开发计划

### 1. 补齐验证

- [ ] 构建含 `run_lua` 的版本，重测体积和空闲内存，标准仍是各 ≤ 100 MB。
- [ ] 在终端界面里批准和拒绝一次 `run_lua`；执行 `while true do end` 时界面仍能输入。
- [ ] 换用固定、支持工具调用的模型，连续 10 次工具调用正确，回调报错后能继续对话。
- [ ] 让 agent 用 `run_lua` 完成一件日常任务，存成 `lua/` 插件，只重启就能使用。

界面卡顿时，把 Lua 改到独立进程，不更换 rig。

### 2. 修正中断

- [ ] 核实并处理：插件工具在常驻线程执行，不在 rig `blocking` 的进程 `Scope` 里，中断对话后 `sh` 可能继续运行到超时。`run_lua` 在 `Scope` 内执行。

完成标准：中断后，插件启动的子进程随即结束，下一次调用正常；有自动化测试。

### 3. 日常可用

- [ ] 决定 Lua 目录放在 `RIG_HOME` 还是 `~/.config/moontack/`。
- [ ] 决定分发方式：自己写 `main.rs` 引用 rig 的 crate 做成单个可执行文件，还是要求用户安装 Rust。
- [ ] 按实际使用需要，再从“暂不做”里挑选功能。

## 已知限制

- **rig 变动快**：版本间有破坏性改动，锁定 `ba13f96`。升级单独进行，并重跑全部测试和体积、内存测量。
- **Lua 沙箱不是安全边界**：agent 本来就能执行 shell，靠确认来把关。
- **`ApprovalPlugin` 只负责询问**：调用必须先带上 `NeedsApproval`，由 `LuaPlugin` 在 `Stage::Gate` 标记。
- **无界面运行没人能确认**：`rig -p` 里需要确认的调用会被直接拒绝。
- **兼容接口**：rig 自带的 OpenAI 连接默认走 Responses，并拒绝目录外的模型名，所以需要 `custom-provider`。rig 不发送 `User-Agent`，有的网关会因此返回 403。
- **插件让程序起不来时**：用 `rig --safe` 启动，只加载 rig 的默认插件。

## 退路

只有出现插件无法解决、必须改 rig 源码的问题时才重新评估。届时用 genai 连接模型、ratatui 做界面；`vm.rs` 和 `host.rs` 大部分可以保留，重写 `lib.rs`。
