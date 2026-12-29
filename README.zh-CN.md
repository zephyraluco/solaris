<div align="center">

<h1>SOLARIS</h1>
<h2><em>一个你可以继续搭建的终端 AI 助手</em></h2>

<p>
    <a href="https://github.com/zephyraluco/solaris"><img src="https://img.shields.io/badge/Built_with-Rust-CE4D2B?style=for-the-badge&logo=rust&logoColor=white" alt="使用 Rust 构建"></a>
    <a href="https://github.com/zephyraluco/solaris"><img src="https://img.shields.io/badge/Version-0.1.0-2E8B57?style=for-the-badge" alt="版本 0.1.0"></a>
    <a href="./LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue?style=for-the-badge" alt="MIT 许可证"></a>
</p>

<p>
    <a href="./README.md">English</a> · 简体中文
</p>

</div>

---

solaris 是一个用 Rust 从零写起的终端 AI 助手。它是一个全屏 TUI 聊天客户端 —— 流式对话记录、Markdown 渲染、一个好用的编辑器、浮层与主题 —— 并建立在一个小而分层的工作区之上：一个内部使用官方 Rig SDK 处理三种模型协议的后端 crate，一个只会跑本地命令与文件的工具 crate，一个认识各种 provider 的平台 crate，一个持有对话、接收后端和工具注册表并使用官方 Rig Agent 完整执行器与 memory的 agent crate，一个返回已连接工具适配器、由应用注册的 MCP crate，以及一个可复用的终端 UI 框架（本应用只是它的其中一个使用者）。

界面是完整的，接上 provider 之后真的会去调用它。接一个 provider（或者干脆只导出一个 API key），每一轮都会通过 SSE 从真实模型流式取回：首个 token 之前会重试，每一轮都会结算 token 与费用。

> [!IMPORTANT]
> **solaris 目前是 v0.1.0，接上 provider 之后真的会去调用它。** Anthropic、OpenAI、Google、OpenRouter、自建的 New API 网关，以及任何 OpenAI 兼容端点（包括本机的 Ollama 或 llama.cpp 运行时）都通过 SSE 真实流式返回：首个 token 之前会重试，每一轮都会结算 token 与费用。
>
> 没有任何离线替身：没有凭据时页脚写作 `unconnected`，发起一轮会直接告诉你该怎么办 —— 运行 `/connect`，或把 provider 的 key 放进环境变量。页脚始终标明当前回答的后端。

> [!NOTE]
> **现在已经具备：**
>
> - 目录所涵盖的三条 wire 协议都有真实客户端，按凭据自动选择
> - 全屏 TUI：保留式组件树、类 flex 布局栈，以及模态 / 内联浮层
> - 流式对话记录，支持 Markdown 渲染与可折叠的思考块
> - 八个内建工具 —— `read`、`write`、`edit`、`ls`、`grep`、`find` 与所在平台的 shell —— 由多轮工具循环驱动
> - 技能（skills）：任何一处在常规目录下的 `SKILL.md` 都会按名字与描述告知模型，而它的完整说明只在任务真的需要时才载入 —— 或者你用 `/skill:<name>` 直接点名
> - 提示词系统：身份、模式、实际工作目录、工具指南、技能清单、项目规则与用户/项目追加说明；`/reload` 可重新加载文件中的说明
> - 中途 steering：流式期间输入的消息加入正在跑的那一轮；`/queue` 则把一条排到它之后
> - 上下文压缩：对话接近模型窗口上限时，较早的消息摘要成一份结构化检查点（再次压缩时是「更新」而不是重写）；在 SDK 任务之间执行，失败不隐式重放
> - 多行编辑器，支持按词移动、`/` 命令补全，以及命令面板
> - 两套配色主题，运行时循环切换
> - Build 与 Plan 两种模式，各有独立强调色与系统提示词
> - 一枚由用户 id 掷出的终端伙伴，可由你命名并持久化
> - 欢迎框，含吉祥物、最近活动与轮换提示
> - 会话统计 —— 轮次、分类 token、费用与上下文占用
> - 凭据、伙伴与历史记录保存在平台配置目录下
>
> **尚未具备：** MCP、会话落盘，以及工具执行前的交互式确认。

---

# 快速开始

## 环境要求

- **Rust 1.85 或更高版本** —— 工作区使用 2024 edition。
- 一个能渲染 24 位色的终端（Windows Terminal、iTerm2、Alacritty、Kitty 等）。
- 标准 `grep` 与 `find`，供 `grep` 与 `find` 工具使用（Linux/macOS 自带；Windows 会自动优先查找 Git for Windows 的 `usr/bin` 目录或 `PATH` 中的 GNU 工具）；没有它们，其余部分照常工作。

## 从源码构建

```bash
git clone https://github.com/zephyraluco/solaris.git
cd solaris

# debug 构建
cargo build

# 优化构建 —— 产物位于 target/release/solaris
cargo build --release
```

## 运行

- **Linux/macOS**：使用系统 `bash` 与原生 POSIX 路径。
- **Windows**：优先检测本机 Git 环境（依次检查 `PATH` 中的 `git.exe`、常见 Git for Windows 安装路径及非 WSL 的 `bash.exe`），存在时默认使用 Git Bash（`bash`）；未检测到 Git 时自动退化为原生 PowerShell（优先 `pwsh`，其次 `powershell`，均不可用时回退到 `cmd /C`，启用 `-NonInteractive` 并统一 UTF-8 输出）。
  - 也可通过 `--tools +powershell,-bash` 或 `--tools +cmd,-bash` 显式切换为 PowerShell / `cmd.exe`。
  - 可在 `settings.json` 中配置 `shell_path`（或设置环境变量 `SOLARIS_SHELL_PATH`）指定自定义 shell 路径，并用 `shell_command_prefix` 配置命令初始化前缀。

```bash
# 在仓库内直接运行
cargo run --release

# 或直接运行构建好的二进制
./target/release/solaris
```

## 命令行参数

| 参数 | 说明 | 默认值 |
| --- | --- | --- |
| `--model <MODEL>` | 启动时使用的模型标识 | 所连 provider 的首个模型 |
| `--provider <PROVIDER>` | 本次运行改用该 provider，但不改动已保存的选择 | 当前 provider |
| `--theme <THEME>` | 启动时使用的配色主题（`dark`、`light`） | `dark` |
| `--plan` | 以 plan 模式启动，而非 build 模式 | 关闭 |
| `-t`, `--tools <LIST>` | 声明哪些工具，整体替换该模式的默认集合；若只由 `+name`/`-name` 组成，则改为在默认集合上增删 | 该模式的默认集合 |
| `--exclude-tools <LIST>` | 在前述选择之后，再撤下这些工具 | 无 |
| `--skill <PATH>` | 在常规位置之外，额外载入一个技能目录或单个 `SKILL.md`；可重复给出 | 无 |
| `--confirm-tools` | 会改动东西的调用（`write`、`edit`、shell）执行前先问一次 | 关 |
| `--print-config` | 打印解析后的配置并退出，不启动界面 | — |
| `-h`, `--help` | 打印帮助 | — |
| `-V`, `--version` | 打印版本 | — |

`--print-config` 是查看 solaris 最终解析结果的最快方式 —— 模型、主题、模式、凭据所在位置、当前由哪个后端回答、会往哪个端点发请求、凭据来自哪里，以及伙伴状态：

```bash
solaris --print-config
```

---

# 使用 solaris

输入框是界面上唯一的文本输入区。输入消息后按 `Enter` 发送，或输入 `/` 唤出命令列表 —— 按 `Tab` 可补全高亮的那条命令。

## 快捷键

| 按键 | 行为 |
| --- | --- |
| `Enter` | 发送输入 —— 或执行 `/` 下的命令 |
| `Alt+Enter` | 插入换行 |
| `Tab` | 切换 build / plan 模式 —— 或补全 `/` 命令 |
| `Ctrl+K` | 命令面板 |
| `Ctrl+T` | 循环切换主题 |
| `Ctrl+O` | 折叠 / 展开思考块 |
| `Ctrl+L` | 清空对话记录 |
| `PageUp` / `PageDown` | 滚动对话记录（鼠标滚轮同样可用） |
| `?` | 输入框为空时显示此帮助 |
| `Esc` | 取消当前打开的内容 |
| `Ctrl+C` | 复制选区、中断当前生成的回答 —— 连按两次退出 |
| `Ctrl+D` | 输入框为空时退出 |
| `Ctrl+V` | 从剪贴板粘贴 |

## 斜杠命令

| 命令 | 说明 |
| --- | --- |
| `/help` | 显示快捷键与命令 |
| `/connect` | 连接模型 provider |
| `/theme [dark\|light]` | 切换配色主题 |
| `/buddy [name <name>]` | 查看你的伙伴 |
| `/model [name]` | 切换当前模型 |
| `/mode` | 切换 build / plan 模式 |
| `/compact` | 摘要这段对话以腾出上下文 |
| `/queue` | 让一个提示词在当前这一轮之后运行 |
| `/skills` | 列出可用的技能 |
| `/skill:<name> [request]` | 载入某个技能的说明 |
| `/reload` | 重新加载技能、项目规则与追加系统说明 |
| `/clear` | 清空对话记录 |
| `/stats` | 显示 token 与费用统计 |
| `/quit` | 退出 solaris |

## 模式

**Build** 与 **Plan** 是同一次对话，区别在强调色、声明的工具集，以及系统提示词里的一段说明。`Tab` 或 `/mode` 在两者之间切换，`--plan` 让你直接以 plan 模式启动。build 模式能执行命令、改动文件；plan 模式只能看，而且**被告知**这一点，而不是让它自己发现工具不见了。

## 工具

模型可以请 solaris 做事。一轮会执行它请求的调用、把结果回给它，再问一次，直到它不再需要工具为止 —— 从你这一侧看，这些都只是同一轮。

| 工具 | 作用 | 默认在哪些模式下声明 |
| --- | --- | --- |
| `read` | 读取文本文件，大文件可用 `offset`/`limit` | build、plan |
| `write` | 新建文件，或整体覆盖 | build |
| `edit` | 对文件做精确文本替换，一次调用可改多处 | build |
| `ls` | 列出目录内容 | plan |
| `grep` | 搜索文件内容，遵守 `.gitignore` | plan |
| `find` | 按 glob 查找路径，遵守 `.gitignore` | plan |
| `bash` / `powershell` | 执行 shell 命令并返回输出（Unix 使用 `bash`，Windows 使用 `powershell` 并在缺失时回退到 `cmd /C`） | build |
| `subagent` | 将独立任务委派给 `explore` 或 `general` | build、plan（仅 `explore`） |

plan 模式声明四个只读工具，并允许委派给只读的 `explore` 子代理，所以计划不会失手改动任何东西。`--tools` 整体替换这套集合，`--exclude-tools` 在此基础上再撤下：

```bash
# 这一次运行只读，不论当前模式
solaris --tools read,grep,find,ls --print "review this project"

# 在模式默认集合上增加一个、并去掉另一个
solaris --tools +grep,-write

# 完全拿掉 shell
solaris --exclude-tools 'bash'
```

条目是工具名或模式，其中 `*` 匹配任意长度字符。若整个列表只由 `+name` 与 `-name` 组成，它就是在模式默认集合上增删，而不是替换 —— 这正是「只加一个工具、不必把其余挨个写出来」的用法。`--print-config` 会打印你启动的那个模式最终解析出的工具列表。

`grep` 与 `find` 直接 shell out 到标准的 `grep` 与 `find`（自动跳过 `.git` 目录），无需额外安装第三方搜索工具；在 Windows 上会自动定位 Git for Windows 附带的 `usr/bin/grep.exe` 与 `usr/bin/find.exe`（并避开 `System32\find.exe`）。若环境缺失，工具会给出明确提示而不会让整轮失败，也可以通过 `--tools` 排除。

每个结果都会回给模型，失败也一样：文件不存在、命令退出码非零、调用参数不合规，都是模型可以处置的事，而不是这一轮的终点。输出会被截断以保证一轮的成本可控 —— 读取类保留前 2000 行或 50KB，命令类保留末尾（失败信息通常在那里）—— 被截断的命令会把完整输出写入一个文件并在结果里报出路径，模型可以分段读回去。

调用发生时就会出现在对话记录里，默认折叠：连续的普通工具合为 `→ Explored: 8 reads, 3 searches`，每个 Shell 命令独立显示为 `→ Shell: cargo test`。点击标题展开或收起；工具组展开后显示每次调用的参数摘要、耗时，并将失败的调用标红，Shell 展开后显示输出。标题始终用 `→` 表示折叠、`↓` 表示展开，不显示转圈动画。运行中的标题不会标红；执行结束后才检查错误，发生错误只将标题标红，不追加提示信息，也不改变你的展开选择。子代理结束时也会汇总内部工具调用的错误。

## 技能

一个技能就是一个装有 `SKILL.md` 的目录：前面是说明「它是什么、什么时候适用」的 frontmatter，后面是具体说明，通常旁边还有脚本与参考资料。

```text
pdf-tools/
├── SKILL.md
├── scripts/
│   └── extract.sh
└── references/
    └── formats.md
```

```markdown
---
name: pdf-tools
description: Extract text and tables from PDF files. Use when reading, converting, or inspecting PDFs.
---

# PDF tools

转换文档前先读 `references/formats.md`，并把该相对路径解析到本技能自己的目录。
```

solaris 只把「这个技能存在」告诉模型 —— 名字、描述和文件位置，别的都不给 —— 因此这些说明在任务真的匹配之前不占任何上下文。描述正是模型据以路由的依据，所以它既要说清技能做什么，也要说清什么时候该用。`name` 可以省略：没有它时，`SKILL.md` 就以所在目录命名。该块还接受 `disable-model-invocation: true`，它会把技能从模型的清单里拿掉，只有 `/skill:<name>` 能触达。

格式遵循 [Agent Skills](https://agentskills.io/specification) 规范，因此为其它 harness 写的技能在这里无需改动即可使用。

技能会在以下目录中查找，顺序即优先级，先认领某个名字的胜出：

| 位置 | 归属 |
| --- | --- |
| `<配置目录>/skills` | 用户 |
| `~/.agents/skills` | 用户 |
| 工作目录下的 `.solaris/skills` | 项目 |
| 工作目录及其祖先目录的 `.agents/skills`，止于仓库根 | 项目 |

用户自己的技能先读，因此一个仓库无法靠夹带同名目录来顶掉你的技能。祖先目录的 `.agents/skills` 按离工作目录由近到远查找；没有仓库时止于文件系统根，`.git` 文件同样算仓库边界。`--skill <path>` 在默认位置之后追加一个目录或单个 `SKILL.md`，相对路径以工作目录为基准。

目录会被递归搜索 `SKILL.md`，而含有它的目录本身就是一个技能，不再继续往下找。真实路径用于文件去重和防止符号链接循环，扫描顺序固定。Frontmatter 使用 YAML 解析器：语法错误、缺少描述、名字冲突会诊断并跳过；名字不符合规范则警告但仍加载。启动诊断输出到 stderr，一个坏技能不会让整段会话停下。

`/skills` 列出找到的技能，并标出各自来自哪里。`/skill:<name> [request]` 立刻载入其中一个，这正是模型自己没有挑中某技能时的用法；名字之后的内容会作为这次请求追加到说明末尾。输入 `/skill` 时，编辑器会把每个技能按名字列出来，并标出来源 —— `[u]` 是用户技能、`[p]` 是项目技能、`[e]` 是 `--skill` 给出的路径 —— 数量超出一屏时，最下面一行会说明当前高亮的是第几个。`/skill:` 单独出现等同于 `/skills`。

显式调用会读取当前文件，并携带文件绝对路径和技能资源目录。隐藏技能仍参与用户补全，标记为 `explicit only`。普通输入、steering 和 follow-up 使用相同的技能展开逻辑，例如 `/queue /skill:pdf-tools extract report.pdf`。未知名称、读取失败或文件格式错误会明确报告，不会把原始命令发给模型。已排队的消息保持入队时读取的技能说明。

## 项目规则与追加提示词

启动时先加载配置目录中的全局规则，再按“仓库根 → 工作目录”加载项目规则；没有仓库时检查祖先目录直至文件系统根。同一目录按 `AGENTS.override.md`、`AGENTS.md`、`CLAUDE.md` 的顺序选择首个存在的文件。真实路径相同的规则只注入一次，每个说明块都保留来源路径。

需要额外系统说明时，可创建 `<配置目录>/APPEND_SYSTEM.md` 或 `<工作目录>/.solaris/APPEND_SYSTEM.md`。两者都会追加，用户说明在前、项目说明在后；内建模式与工具指南仍保留，提示词也明确写出实际工作目录。

修改规则或追加说明、增删技能、修改技能名称与描述后，运行 `/reload`。它会同步更新 Agent 的资源和编辑器补全，不清空会话历史。正在运行的一轮（含其排队后续任务）或压缩尚未结束时，重载延后到空闲时应用。工作目录加载失败会保留旧资源，单个坏文件则给出诊断。显式调用技能时，正文修改无需重载，下次调用就会重新读取。

库调用方可以使用 `ResourcePaths::load()`、`AgentOptions::with_prompt_context()`，并在空闲边界调用 `Agent::replace_resources()`。Agent 的消息队列通过 `try_push()` 返回技能展开错误。

## 伙伴

每位用户都会有一枚终端伙伴，显示在欢迎框里，并会在若干待机帧之间做动画。它的*骨架* —— species、rarity、eyes、hat、shiny —— 由你的用户 id 经 FNV-1a 哈希确定性地掷出，因此你的伙伴是稳定的，也无法被手工篡改。它的*灵魂* —— 名字、性格与孵化时间 —— 会写入 `companion.json`，由你用 `/buddy name <name>` 来设置。

## Provider

`/connect` 打开的是一个内联向导，它会接管输入区，而不是弹出一个浮层。向导会依次让你选择 provider，并填上该 provider 认证所需的内容：API key、OpenAI 兼容的 base URL 加 key，或者对于本机运行时什么都不用填。目录中涵盖 Anthropic、OpenCode Go、OpenAI、Google、OpenRouter、自建的 New API 网关，以及本地 Ollama/llama.cpp 运行时。多数条目会列出自己提供的模型；网关与自定义端点则是让你自己填 URL 和 key，然后由 solaris 去问它有哪些模型。凭据保存在 `auth.json` 中，并在任何展示处以掩码显示。

三条 wire 协议就覆盖了整个目录，而**由模型决定它走哪一条**：Anthropic Messages API 用来访问 Claude 系模型；OpenAI Chat Completions API 是兼容性下限，Google、OpenRouter、New API、本机 Ollama/llama.cpp 以及任意自定义端点都走它；OpenAI 的模型则使用更新的 Responses API。provider 自己那条 wire 是它表里没有列出的模型的兜底 —— 正因如此，一把 OpenCode Go 的 key 就能让 GPT 系走 Responses API、Claude 系走 Messages API，其余走兼容下限。key 按承载它的那条 wire 的方式走：`x-api-key` 走 Messages API、Bearer 走 OpenAI 系 —— opencode 的 Go 网关也是这个规矩（它的 `/v1/messages` 只认 `x-api-key`，OpenAI 兼容路径认 Bearer）。按会话路由的平台还会被明确告知当前是哪个会话，Go 就是靠它把请求归到订阅计划、而不是扣到按量计费的余额上。

### 环境变量

在 `/connect` 中选择 **OpenAI** 会直接显示浏览器授权网址，不再要求填写 API key。按 `c` 复制完整链接，在与 solaris 同一台机器的浏览器中登录 OpenAI / ChatGPT 并授权；官方 SDK 监听本机 1455 端口，被占用时尝试 1457；浏览器回调后，向导自动进入模型选择。按 Esc 取消，五分钟未完成则超时；两个回调端口都被占用时，请释放其中一个再重试。账户必须具备 OpenAI 授予的 Codex 使用权限，ChatGPT 授权不等于取得通用 OpenAI API key。

PKCE、随机 state、浏览器回调和令牌交换由官方 Rig Authenticator 处理。访问令牌、刷新令牌、ID 令牌、过期时间和账户 ID 保存在本机 `auth.json`，**这是敏感文件，请勿提交或分享**（Unix 上写入权限为 `0600`；Windows 使用所在用户目录的 ACL）。获取模型清单或发送新一轮请求前会刷新临近过期的令牌并保存更新。账户令牌仅发给固定的 ChatGPT/Codex 集成端点，忽略 `OPENAI_BASE_URL` 和 `OPENAI_API_KEY`，不会被转发到自定义网关。模型选择只展示账户的远程 Codex 清单，按服务端优先级排序并遵守可见性标记，不再提供内置兜底模型。加载中、空清单和请求失败均会明确提示；按 `r` 重试，或重新打开 `/model` 刷新。清单使用的 Codex 协议版本独立于 Solaris 自身版本，因为 OpenAI 会按 Codex 客户端版本筛选模型。

其他情况下，环境里的 key 优先于 `auth.json`，而且只靠它就能跑：`ANTHROPIC_API_KEY=… solaris` 完全不需要 `/connect`。未保存 ChatGPT 授权时仍兼容既有 OpenAI API key 文件及环境变量配置。

| 变量 | Provider |
| --- | --- |
| `ANTHROPIC_API_KEY`、`ANTHROPIC_BASE_URL` | Anthropic |
| `OPENAI_API_KEY`、`OPENAI_BASE_URL` | OpenAI |
| `GOOGLE_API_KEY` 或 `GEMINI_API_KEY` | Google |
| `OPENROUTER_API_KEY`、`OPENROUTER_BASE_URL` | OpenRouter |
| `SOLARIS_LOCAL_BASE_URL` | 本机运行时（默认 `http://localhost:11434/v1`） |

### 预期行为

- **流式**。文本与思考随模型产出即时到达；流式过程中 `Ctrl+C` 会通过断开连接来取消本次请求。
- **重试**。`429`、`5xx` 或连接中断会退避重试最多三次，但**只在第一个 token 之前** —— 之后重试会重复输出，所以改为直接报告失败。
- **token 与费用**。`/stats` 会按输入、输出、缓存读 / 缓存写分类结算一个会话并计价。费用只读取 Rig 响应的 `usage.cost`，作为标准 API 单价参考而非账单；未知费用保持未知。若服务端完全没有报告用量，这些数字由 Rig 原生消息计数器估算，`/stats` 会用 `≈` 标出。
- **prompt 缓存**。solaris 是**主动请求**缓存的：Anthropic 走 `cache_control` 断点（打在最后一条消息上），OpenAI 只在端点是 OpenAI 自家时发 `prompt_cache_key`。`/stats` 里那两行缓存数字之所以会有值就是因为这个；也是长对话每轮越来越便宜的原因 —— 不变的前缀会以缓存读的价格回来。
- **上下文**。`/stats` 分别给出 `session tokens`（本会话累计花掉的）和 `context used`。只有后者说明窗口有多满：它等于最后一轮上报的用量，加上其后新提交内容的估算量。把整个会话的轮次相加会无限增长，对「单次请求的窗口」毫无意义。
- **思考**。只有当上游真的推了推理内容（`thinking_delta`、`reasoning_content`、`reasoning`）时才会出现思考块；solaris 目前不下发 Anthropic 的 `thinking` 参数，因为不支持的模型会连带整个请求一起拒绝。
- **模型名。** 连上之后 solaris 会去问 provider 有哪些模型（`GET /models`——两条 wire 都实现的唯一清单接口），并用它们填 `/model`；目录里认识的那些会带上描述与单价。**上次为该 provider 选的模型会被记住** —— 就存在 `auth.json` 里（与「当前 provider」同一处），新会话直接沿用它；没有记录时才用其中的第一个，因为空模型名 provider 不会接受。主题与模式同样会被记住，存在 `settings.json`。provider 不肯回答时，选择器退回内置目录；若目录里也没有，`/model` 会说明情况，而不是发一个空名字去换一个 400。`--model` 或 `/model <name>` 指定过的名字则原样保留，哪怕没有任何清单列过它。
- **错误。** key 被拒、模型不存在、触发限流、账户余额不足，都会带上服务端自己的说法以及下一步该做什么。页脚始终显示当前回答的后端，所以没有凭据的会话会写 `unconnected`，而不会写出一个它从未调用过的 provider。

---

## 子代理

模型可以调用 `subagent` 工具，将独立任务委派给子代理：

```json
{"agent":"explore","prompt":"查找账户授权的入口，说明相关文件和调用关系，不修改文件。"}
```

- **`explore`** 只能读取、搜索和列目录；**`general`** 可在 Build 模式中执行实现任务。Plan 模式拒绝 `general`。
- 子代理使用当前 provider / 模型和独立对话，继承项目规则、技能、审批策略、工作目录及显式工具允许 / 排除列表，但不会读取主代理的历史。请在 `prompt` 中提供必要背景与约束。
- **前台调用（默认）**：省略 `background` 或设为 `false`，主代理等待结果再继续；逐个调用即串行。同一轮的独立调用可按工具并行上限同时执行（默认 4 个）。
- **后台调用**：设置 `"background":true`，立即返回 `{"task_id":"subagent-1","status":"started"}`，主代理可以继续其他工作。完成或失败后自动通知，并在模型轮次之间交付最终报告，无需轮询。前台与后台子代理共享运行上限，超出的任务排队。
- 后台任务属于当前回合：主代理没有其他工作时等待结果，收到通知后继续整合，全部处理完才结束回合。不支持跨回合或进程退出后继续运行。
- 子代理共享工作区与文件修改锁，**不是文件系统沙箱**；并行修改任务应分配互不重叠的文件。
- 禁止子代理递归委派。每个任务最多请求模型 20 次（含上下文压缩）、运行五分钟，返回报告限 16 KiB。子代理失败作为工具错误交还主代理处理，不会将子代理思考和中间输出拼入主代理回复。
- Ctrl+C 或放弃主代理流也会取消子代理。子代理 token 与费用纳入会话总计，但独立上下文不计入主代理上下文占用。对话中展示 `subagent` 工具结果，状态栏报告子任务进展。
- 每个子代理默认折叠为一行操作统计：运行中显示转圈，完成后显示 `→`。点击标题行展开内部工具调用，箭头变为 `↓`；再次点击折叠。前台和后台使用相同显示，后台启动确认不会被误认为任务已完成。
- 使用 `--exclude-tools subagent` 禁用；库调用方也可以使用 `AgentOptions::with_subagents(false)`。

后台调用示例：

```json
{"agent":"explore","prompt":"查找测试覆盖缺口，返回相关路径和建议，不修改文件。","background":true}
```

不含持久子会话、恢复 ID 或单独指定子代理模型。五分钟期限包含等待运行名额的时间。

# 配置

## 状态存放位置

solaris 会解析出一个统一的状态目录，优先级如下：

1. `$SOLARIS_CONFIG_DIR`（若已设置）—— 便于把临时会话与真实配置隔离开。
2. Windows 上为 `%APPDATA%\solaris`。
3. 其他平台为 `$XDG_CONFIG_HOME/solaris`，回退到 `~/.config/solaris`。

`--print-config` 会打印它实际解析到的路径。

技能放在该目录下的 `skills/`；见[技能](#技能)。

## 文件

| 文件 | 内容 |
| --- | --- |
| `auth.json` | `/connect` 写入的凭据，以 provider id 为键，另含当前 provider 与模型。 |
| `companion.json` | 伙伴的灵魂：名字、性格与孵化时间。 |
| `recent.json` | 最近活动，用于欢迎框展示与提示轮换。 |

三者都是纯 JSON。文件缺失或不可读会被当作空处理，因此删掉其中一个只会重置那部分状态 —— 绝不会导致应用无法启动。

---

# 致谢

solaris 是从两个项目移植 / 借鉴设计的 Rust 实现，源码在相关位置都做了标注：

- [**claurst**](https://github.com/Kuberwastaken/claurst) —— 终端伙伴、两栏欢迎框、内联 `/connect` 流程，以及 provider 目录的形态，都沿用了它的设计。
- **`@earendil-works/pi-tui`** —— 保留式组件树的 TUI 设计（由应用持有焦点与浮层、类 flex 的布局栈）沿用了该库的做法；`solaris-tui` 中每个移植自它的模块都在文件头注明了出处。

## 模型目录与参数覆盖

模型能力、限制、编码规则和参考价格统一来自 Rig 官方 Catalog。加载顺序为
Rig 内置目录 → 用户显式覆盖。Solaris 不下载、缓存或后台刷新外部模型元数据，
也不维护自己的快照、schema 或价格解析器。目录随 Rig 依赖升级更新。

全局 `models.json` 改为三个对象：

- `providers`：命名端点，包含 `protocol`、`base_url` 和可选的 `credential` 引用。
- `models`：命名模型，包含 `provider`、`request_id`、可选的 `metadata` 和 `output_tokens`。
- `overrides`：Rig 官方覆盖格式，以厂商、`models` 和模型行组织参数。

完整示例见 [英文配置说明](README.md#model-capabilities-and-offline-model-lists)。
运行 `solaris --model fast` 可选择示例中的命名模型及其端点。
`request_id` 原样发送给服务端，`metadata` 如 `anthropic/claude-sonnet-4-5`
只绑定模型事实，不改变端点或协议。自定义端点支持 `openai-chat`、
`openai-responses` 和 `anthropic-messages`；凭证引用 `auth.json` 已保存的 API 凭据，
不允许转发 ChatGPT 账户令牌。

不再兼容旧版 `models` 数组、`capabilities`、`price_tiers` 等配置。
迁移时将别名改为命名模型，将 `catalog` 改为 `metadata`；模型能力和价格改用
官方覆盖行中的 `tool_call`、`modalities`、`limit`、`cost` 和 `rig` 等字段。
模型匹配采用官方规则；未知网关只对允许的主流厂商执行唯一 ID 匹配，歧义保留未知。
未知上下文由应用采用 128,000 token 预算回退，默认回复预算最多 8,192 token。

费用只读取 Rig 响应中的 `usage.cost`，Solaris 不按 token 再计算或回退估算。Rig 的费用为标准 API 单价参考值，不包含长上下文阶梯、服务等级及托管工具费用。
网关继承厂商价格时标记为参考价；未知价格保持未知，账户订阅不使用 API 价格。
每次请求固定一份官方模型事实，`--print-config` 显示解析结果。
远程可用模型列表单独缓存，不与模型参数目录混合。

## 上下文投影与请求计费

上下文占用从内存消息投影计算，与累计费用独立。每条有效模型回复关联该次请求的
usage，后续工具结果和用户消息只补充估算。缓存 token 在该次请求中计算一次；
模型、提示词、工具集合及压缩边界共同决定旧计量是否有效。压缩后暂时显示未知，
内部仍估算新投影；旧会话缺少实测数据时使用估算，不从累计消耗反推上下文。

加载规则和技能时准备模型可见路径。
`/reload` 在后台加载，空闲时发布，多个重载串行处理。请求准备复用已加载资源；
UI 只读取非阻塞快照，不重建提示词、不读文件、不启动 shell。
会话恢复直接使用消息中的计量元数据，没有独立的恢复校验回写任务。

每次模型请求完成即记录用量与 Rig 返回的费用，包含自动和手动摘要，因此后续失败或取消
不会丢失已确认的消耗。子 Agent 消耗不计入父上下文占用。小窗口模型使用缩减的
默认输出预算和自适应压缩保留量。流式 `ContextUsageUpdated` 表示上下文占用，
成功任务的 `TurnComplete.usage` 保持累计语义。

SDK memory 是唯一消息存储，不导入旧 SQL 上下文。分叉复制原生消息、身份和压缩旁注，后续修改相互独立。恢复时由 Rig 修复工具配对，并为缺失结果标注中断及核查副作用提示。

账本和核心累计值保留 SDK 费用完整性；缺失或部分费用不会变成完整费用。启用费用预算时，无法取得完整费用会停止执行。当前 UI 仍显示已知费用小计，不按 token 回退计价。

会话执行统一通过运行时命令，事件序号在持久恢复后继续增长；模型发现由独立 provider 服务提供。当前会话数据库为 schema 4，旧版明确拒绝打开，不自动迁移。原生 memory 写入有 journal 检查点，请求结算按标识去重。模块边界见[架构文档](docs/ARCHITECTURE.md)。
