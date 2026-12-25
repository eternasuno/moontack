# Moontack 开发方案

Moontack 是一个独立的终端 agent，基于 [rig](https://github.com/0xPlaygrounds/rig) 开发，以编译好的单个可执行文件发布。所有配置和插件都用 Lua 写，和 Neovim 一样。

**已定方向**：

- **独立程序**：自己写 `main.rs`，把 rig 的 crate 当库使用。不 fork rig，不改 rig 源码，不自己写内核。
- **单文件发布**：用户不需要安装 Rust 或 `rig` 命令，程序运行时也不编译任何东西。
- **只用 Lua 配置和扩展**：`init.lua` 是唯一的配置入口，模型接口、默认模型、界面选项、工具和命令都在 Lua 里设置，没有需要用户编写的 TOML。功能优先用 Lua 写；Rust 只负责程序入口、Lua 宿主和 Lua 做不到的底层接入。

## 范围

| 处理 | 内容 |
| --- | --- |
| 沿用 rig | 终端界面、模型和登录、`read` / `edit` / `write` / `shell`、会话保存、上下文压缩、确认 |
| 不编入 | skills、欢迎页、远程主机、流量记录，依赖编译的 `ReloadPlugin`、`UpdatePlugin`、`PluginsPlugin`，以及直接读写 `settings.toml` 的 `DefaultsPlugin` |
| 自己写 | `moontack`（程序入口、启动器）、`moontack-lua`（Lua 配置、工具、命令、`run_lua`）、`custom-provider`（兼容 OpenAI 格式的接口） |
| 第一版不做 | 事件钩子、快捷键、Lua 界面 API、第三方插件目录和安装；之后按这个顺序考虑，都用 Lua 接口提供 |
| 暂不做 | 模型接口的非标准要求（如 Command Code 的会话 ID 请求头）、插件审批和 hash、跨会话归纳、应用内更新 |

## 架构

```text
moontack（单个可执行文件）
  启动器角色：设置数据目录、启动 agent 子进程、处理会话切换和退出
       │ 再次运行自身
  agent 角色：先执行 init.lua，再按结果构建固定的插件组合
    终端界面 ── 内核 rig-ecs ── 模型连接 ── custom-provider ── 兼容接口
                     │
               LuaPlugin（lib.rs）：注册工具和命令、默认模型、标记确认、转发调用
                     │ channel
       ┌─────────────┴──────────────┐
 插件 VM（常驻，独立线程）     run_lua VM（每次新建，跑完丢弃）
 执行 init.lua 和 lua/*.lua     执行模型写的代码
       └── 共用 host.rs：fs、sh、http、json；vm.rs：require ──┘
```

- **为什么需要启动器角色**：rig 的 agent 脱离启动器也能运行，但 `/new` 和 `/resume` 会被拒绝，残留的子进程也没人清理。`rig-cli` 的启动器绑定了 cargo 编译，不能直接用，所以用 `rig_harness_protocol` 的公开接口（`Launch`、`RunDir`、`AgentEnd`）写一个不含编译的版本。
- **插件组合**：在 `main.rs` 里固定，参照 rig 生成的 `main.rs`（`rig-cli/src/project.rs` 的 `main_rs`）。用户不能通过配置增减 Rust 插件。
- **启动顺序**：agent 角色先启动插件 VM 并执行 `init.lua`，再创建 rig 的 `App`。收集到的设置转成 TOML 文本，用 `Settings::from_toml` 注入；模型接口作为 `CustomProviders` 注入。两者都要在相关插件构建之前插入。VM 用的 `Processes` 也提前创建，并作为同一份资源交给 rig。启动器角色不执行 Lua。
- **默认模型**：以 `init.lua` 为准，新会话启动时设置。`/model` 只影响当前会话，不改写配置；恢复的会话沿用自己的模型。
- **目录**：配置和数据分开。配置在 `~/.config/moontack/`，可用 `MOONTACK_CONFIG` 指定；会话、登录凭据等数据在 `~/.local/share/moontack/`，可用 `MOONTACK_DATA` 指定。默认位置遵循 `XDG_CONFIG_HOME` 和 `XDG_DATA_HOME`，macOS 也一样。启动器通过 `Launch.home` 把数据目录传给 rig，不使用 `~/.rig`。
- 增删 Lua 文件只需重启，不需要编译。
- 插件工具和命令共用一个 VM 线程，逐个执行。
- 命令是带 `Name` 和 `SlashCommand` 的实体，在 `Startup` 里注册。输出通过 `Notice` 显示，不进入模型上下文。

| 路径 | 内容 |
| --- | --- |
| `crates/moontack/` | 程序入口、启动器角色、插件组合 |
| `crates/moontack-lua/src/lib.rs` | Bevy 插件：注册、默认模型、确认、命令输出 |
| `crates/moontack-lua/src/vm.rs` | VM 创建、插件线程、`agent.*`、`require`、超时、中断 |
| `crates/moontack-lua/src/host.rs` | 注入函数 |
| `crates/custom-provider/` | 取自 rig 的 `corpus/base/src/custom_provider.rs`，改为接收 Lua 传来的配置、不再读文件；升级 rig 时与上游对照 |
| `.lab/`（不进 git） | rig 源码、开发用的配置和数据目录 |

## Lua API

用户文件在配置目录的 `init.lua` 和 `lua/`。`require("a.b")` 加载 `lua/a/b.lua`。新模块要在 `init.lua` 里 `require` 并注册，只放进 `lua/` 不会生效。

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
agent.provider({
  name = "lab",
  base_url = "https://gateway.example.com/v1",
  api = "openai-chat",
  headers = { ["User-Agent"] = "moontack" },
  models = {
    { id = "<model>", context_window = 200000, max_output = 8000 },
    { id = "<claude-model>", api = "anthropic" },
  },
})

agent.config({
  model = { default = "lab/<model>" },
  activity = { animate = false },
})

require("rss").setup()
```

| 函数 | 行为 |
| --- | --- |
| `agent.config(options)` | `model`（`default`、`effort`、`cache`）和 `system_prompt` 由 Moontack 处理；其余键对应 rig 的同名设置表，如 `status`、`compaction`。多次调用时，后面的值按键覆盖前面的 |
| `agent.provider(spec)` | 添加一组模型。provider 提供名称、共用的密钥和 `headers`。密钥默认用 `moontack auth login <名称>` 保存的，也可以改用 `key_env` 或 `key_command`；`api` 和 `base_url` 可以写在每个模型上，provider 上的值只是默认值。`api` 可选 `openai-chat`、`openai-responses`、`anthropic`。只能使用 `models` 里列出的模型 |
| `agent.tool(spec)`、`agent.command(name, help, run)` | 注册工具和斜杠命令 |
| `fs.read(path)`、`fs.write(path, content)` | 相对路径从项目目录算；不创建上级目录 |
| `sh(command)` | 返回 `{ stdout, stderr, code }`；非零退出不报错，超时会结束整个进程组 |
| `http.get(url)` | 返回正文；跟随重定向；非 2xx 报错 |
| `json.encode(value)`、`json.decode(text)` | JSON 的 null 变成 nil |

- **调用时机**：`agent.*` 只能在 `init.lua` 加载期间调用；`run_lua` 里没有 `agent`。
- **返回值**：字符串按 UTF-8 返回，无效字节会被替换；nil 变成空字符串；其他值转成 JSON，不能转换时报错。
- **错误**：回调报错会作为工具结果返回给模型；`init.lua` 报错时显示提示，保留报错前已完成的配置和注册，agent 照常启动。设置的值不合法时，rig 会拒绝启动并说明原因。
- **超时**：加载、工具、命令、`run_lua` 每次从开始执行起有 30 秒（`CALL_TIMEOUT`），不含排队。文件读写等阻塞操作和进程清理可能使实际时间更长。常驻 VM 超时或中断后，已修改的 Lua 状态不会回滚。
- **中断**：中断对话会停止正在运行的工具：`sh` 的进程组先收到 SIGTERM，2 秒后仍未退出则强制结束；Lua 代码随即停止；排队中的调用不再执行。正在进行的 `http.get` 要等到返回或超时，斜杠命令不受影响。
- **确认**：`write`、`edit`、`shell`、`run_lua` 每次都要确认；插件工具只在 `confirm = true` 时确认。插件工具内部调用 `sh`、`fs.write` 不会再次确认。

## 搭建环境

以下是开发者的步骤，用户只需要可执行文件和 `init.lua`。需要 Rust 1.97.1 以上，支持 Linux 和 macOS。rig 是锁定提交的 git 依赖，cargo 会自动下载；`.lab/rig` 只用来查源码，可以不检出。工具链由 devenv 提供，命令在 `devenv shell` 里运行：

```bash
mkdir -p .lab/config/lua .lab/data
cargo test -p moontack-lua     # 不需要模型
```

用开发目录运行：

```bash
export MOONTACK_CONFIG="$PWD/.lab/config" MOONTACK_DATA="$PWD/.lab/data"
cargo run -p moontack
cargo run -p moontack -- -p "/rss"
```

先把上面的 `init.lua` 和 `lua/rss.lua` 示例放进 `.lab/config/`，换成实际的接口和模型，再运行 `cargo run -p moontack -- auth login lab` 保存密钥。

## 试验结果

2026-12-25，rig 提交 `ba13f96`（0.48.0-rc.3），aarch64 Linux。这些结果来自用 `rig` 启动器构建的插件原型，只说明方向可行，不能代替对 `moontack` 发布版的测量。

| 项目 | 标准 | 结果 |
| --- | --- | --- |
| 体积 | ≤ 100 MB | 通过：裁剪后 44.1 MB，加两个插件（不含 `run_lua`）46.6 MB |
| 空闲内存 | ≤ 100 MB | 通过：裁剪后静置 1 分钟 50.1 MB，含启动器；未与 Pi 对比 |
| 工具 | 连续 10 次正确，报错不退出 | 模拟模型下通过；真实模型发起的 6 次都正确，之后因免费模型限流中止 |
| 命令 | `/rss` 可运行，输出不进上下文 | 通过 |
| 死循环 | 超时终止，界面不卡 | 自动化测试中能超时终止；界面是否卡顿未测 |
| `run_lua` | 注入函数、超时、确认 | 自动化测试通过（整个 `moontack-lua` 共 14 项）；未在真实 agent 里运行 |
| 完整流程 | 加 Lua 插件只需重启 | 未测 |

## 开发计划

### 1. 独立程序

- [x] rig 改成锁定提交的 git 依赖，编译不再需要 `.lab/rig`。aarch64 macOS 上现有测试全部通过。

启动器部分对照 `rig-cli/src/run.rs`，去掉编译、升级和版本回退：

- [x] **插件组合**：新建 `crates/moontack`，始终包含 `ApprovalPlugin` 和 `LuaPlugin`；`rig-basics` 启用 `tui` 特性。
- [x] **Lua 配置**：把 `init.lua` 的加载从 `Startup` 提前到创建 `App` 之前，增加 `agent.config` 和 `agent.provider`，并在报错时保留已完成的配置。用自己的插件设置默认模型、推理强度和缓存，取代 `DefaultsPlugin`。
- [x] **区分角色**：同一可执行文件有启动器和 agent 两个入口；agent 里的 shell 再运行 `moontack` 时，必须作为新的启动器启动。
- [x] **启动 agent**：用 `Launch::agent` 运行自身，传入 `RunDir`、`Carry.session`、`Carry.reason` 和 `launcher: Some(Stamp)`。缺少会话或启动器信息时，rig 会拒绝切换会话。
- [x] **参数**：支持 `-p`、`-r <会话>`、`--answer` 和 `--version`。agent 不接受 `-r`，由启动器处理后，把其余参数转成 `Invocation::to_args` 的格式。
- [x] **会话**：新建用 `claim_new_session`，恢复用 `hold_existing`，运行期间一直持有锁。在 `saved_directory` 记录的目录里启动。切换时先取得新会话的锁再释放旧锁，失败则回到原会话并提示。
- [x] **进程**：每次启动 agent 前调用 `clear_messages`；转发终止信号并等待 agent 退出；异常退出时恢复终端。切换会话时保留后台任务，最终退出时才调用 `kill_left_groups`。
- [x] **名称**：换掉用户和模型能看到的 rig 名称。系统提示词用自己的插件设置，可由 `agent.config` 的 `system_prompt` 覆盖；终端标题写死了 `rig`，所以不用 `TuiPlugins`，改为 `TuiPlugin` 加所需组件，并省略 `TerminalTitlePlugin`；恢复会话的提示由启动器输出；`run_lua` 描述不再提 `RIG_HOME`。其余改不了的记入“已知限制”。

完成标准：在没有 Rust 和 `rig` 命令的环境里，单个可执行文件能对话、`/new`、`/resume`、`-r` 恢复会话、运行 `/rss`；从其他目录恢复会话时，工具仍在原项目目录执行；重复打开同一会话会被拒绝，切换失败时原会话仍可用；收到 SIGTERM 或 agent 崩溃后终端正常；不读写 `~/.rig`；只写 `init.lua` 就能配置模型接口、默认模型和界面选项，不需要任何 TOML；`/model` 不改写配置；`init.lua` 中途报错时，之前配置的模型仍可用；修改 Lua 后重启即生效；退出后没有残留的受管子进程。

**已完成**（2026-12-25，aarch64 macOS）。以上行为由 `crates/moontack/tests/launcher.rs` 覆盖。初测 release 版 44.3 MB，静置 1 分钟后两个进程的 RSS 合计约 55 MB。在没有 nix 和 Rust 的干净机器上运行，留到第 4 步与打包一起验证。

### 2. 修正中断

修正前，插件工具在常驻线程执行，不在 rig `blocking` 的进程 `Scope` 里，中断后 `sh` 会继续运行；`run_lua` 的 `sh` 会被停止，但它的 Lua 代码仍会继续运行到超时。

- [x] 在 `blocking` 内取 `Scope::current()`，随任务传到 VM 线程，用 `scope.enter(...)` 执行回调。
- [x] 改用 `DynamicTool::new_with_context` 取得 `CancelToken`，在任务出队时和 Lua interrupt 中检查，两类工具都适用。

不在范围内：正在进行的 `http.get` 等到返回或超时；斜杠命令不随对话中断；脚本主动留在后台的进程不保证结束。

完成标准，均有触发真实中断的自动化测试：`sh` 的进程组在 rig 的宽限期（至少 2 秒）后、原定超时前结束；Lua 死循环停止；排队中的调用不再执行；之后的调用正常。

**已完成**（2026-12-26，aarch64 macOS）。由 `crates/moontack-lua/src/tests.rs` 里以 `stop_turn_` 开头的测试覆盖。rig 默认逐个执行同一轮里的插件工具调用，所以排队用斜杠命令占用 VM 来测。

### 3. 验证发布版

以下都用同一个 release 可执行文件，并记录版本、平台和内存统计方法。之后依赖、插件组合或配置方式有变，就重跑受影响的项目：

- [x] 体积 ≤ 100 MB；静置 1 分钟后，启动器和 agent 两个进程的内存合计 ≤ 100 MB。
- [x] 在终端界面里批准和拒绝一次 `run_lua`；执行 `while true do end` 时界面仍能输入。
- [x] 换用固定、支持工具调用的模型，连续 10 次工具调用的参数和结果都与预期一致，回调报错后能继续对话。
- [x] 让 agent 用 `run_lua` 统计当前项目各类文件的行数，再存成 `lua/` 插件并在 `init.lua` 注册；重启后调用，结果与命令行统计一致。

**已完成**（2026-12-26，aarch64 macOS 27.3.1，提交 `1720915` 的 release 版，模型 `codex/gpt-6-luna`，走 `openai-responses`）。界面项目在 tmux（120×40）里操作：

| 项目 | 结果 |
| --- | --- |
| 体积 | 44.4 MB（44378080 字节） |
| 空闲内存 | 启动并静置 1 分钟后，`ps` 的 RSS：启动器 9088 KB，agent 46896 KB，合计约 55 MB |
| 批准和拒绝 | 批准前和拒绝后都没有写文件，批准后写入成功 |
| 死循环 | agent 占满一个核时，输入约 60 ms 内显示；按 Esc 后 3 秒内 CPU 归零。调用超过 15 秒被 rig 转为后台后，按 Esc 同样能停止 |
| 工具调用 | 同一轮对话里连续 10 次，参数和结果都正确；第 11 次回调报错后，模型正常回答 |
| 写插件 | agent 写出 `lua/loc.lua` 并注册；重启后调用，44 个文件、8 类的行数与命令行统计一致 |

界面卡顿时，先查清卡在 `init.lua` 同步加载还是运行时。确认是进程内执行 Lua 造成的，才把 Lua 改到独立进程，并重测同一标准。

### 4. 发布

- [ ] 为 Linux 和 macOS 的 x86_64、aarch64 构建可执行文件，附带所用依赖的许可证，包括 `crates/moontack/LICENSE-rig`。
- [ ] macOS 打包时去掉 nix 依赖：devenv 编译出的文件会链接 `/nix/store` 里的 libiconv，在没有 nix 的机器上无法启动。用 `install_name_tool -change <nix 路径> /usr/lib/libiconv.2.dylib` 替换，再用 `codesign -f -s -` 重新签名；用 `otool -L` 确认没有 `/nix/store`。已在副本上验证可行。

完成标准：在每个平台的干净环境里，下载、用 `init.lua` 配置模型、对话和加载 Lua 插件都能成功。

## 已知限制

- **rig 变动快**：版本间有破坏性改动，锁定 `ba13f96`。自写的启动器依赖 rig 的启动协议，升级时要与 `rig-cli/src/run.rs` 对照，并重跑全部测试和测量。
- **Lua 代码受信任**：Lua 沙箱不是安全边界。`init.lua` 和它加载的模块启动时直接执行，不经确认；批准 agent 修改这些文件，等于允许它在以后每次启动时执行代码。
- **单次原生调用不能中途停止**：中断和超时只在 Lua 代码执行时检查。一次很慢的 `string.find` 之类的调用要等它返回才会停，期间其他插件工具和命令都要等待。
- **设置报错会提到 `settings.toml`**：设置经 rig 的 TOML 接口注入，值不合法时，rig 的提示里写的是这个文件名。
- **个别提示仍写着 rig**：`moontack replay` 的帮助和报错、`--json` 的协议提示，以及拒绝启动时的 `rig:` 前缀都写死在 rig 里，没有公开接口可改。
- **切换失败会结束后台任务**：切换到的会话无法启动而退回原会话时，原会话留在后台的任务会被结束，与 rig 的行为一致。
- **用户级 `AGENTS.md` 在数据目录**：rig 从自己的主目录读取它。用户级指令建议写在 `system_prompt` 里，项目里的 `AGENTS.md` 不受影响。
- **自定义接口不支持推理强度**：`effort` 对 `agent.provider` 添加的模型不生效，启动时会提示已恢复默认；rig 没有为自定义接口提供参数映射。对内置接口的模型有效。
- **Command Code 的部分套餐暂不可用**：从 2026-12-23 起，GOAT、Pro、Max 套餐的请求缺少会话 ID 会返回 400，而 Moontack 还不发送它。
- **密钥可被读取**：`auth login` 把密钥明文存在数据目录的 `auth/keys/<名称>.json`，权限 600，格式与 rig 的 `/login` 相同。`read` 不需要确认，也没有启用脱敏，所以不能阻止 agent 读取。
- **界面里的 `/login` 不认自定义接口**：自定义接口用 `moontack auth login`；`/logout` 对两者都有效。
- **`ApprovalPlugin` 只负责询问**：调用必须先带上 `NeedsApproval`，由 `LuaPlugin` 在 `Stage::Gate` 标记。
- **无界面运行默认没人能确认**：`-p` 里需要确认的调用会被拒绝，除非传入 `--answer=allow`。
- **兼容接口**：rig 自带的 OpenAI 连接默认走 Responses，选择模型时拒绝目录外的名称，所以需要 `custom-provider`。试验所用的接口没有自动附带 `User-Agent`，有的网关会因此返回 403。

## 退路

只有确认问题出在 rig 的公开接口上、必须改 rig 源码时才重新评估。届时用 genai 连接模型、ratatui 做界面；`vm.rs` 和 `host.rs` 大部分可以保留，重写 `lib.rs` 和程序入口。
