<a id="testing"></a>
# 测试

[English](../testing.md) · 简体中文

```sh
scripts/test.sh
```

所有测试都在容器（`tests/docker/compose.yaml`）中运行，使用无法访问互联网的内部网络。端到端测试套件是 `tests/` 下独立的 Bun 包，本地机器镜像将其安装到 `/app`：

- `remote` 运行 sshd、sshfs、bubblewrap 和真正的 Claude Code CLI，后者与 `mockapi` 通信。
- `mockapi` 是可通过脚本编排的 Anthropic Messages API（`tests/mock-api/server.ts`）。测试注册一段对话，由工具调用和随后的文本组成，文本可以引用上一次工具调用的结果；测试会检查 claude 发出的每个请求，包括工具列表和系统提示词。
- `local` 包含从本 crate 构建的 claudette，以及测试所需的 Bun、Agent SDK、ssh 和 git。镜像中不包含 Agent SDK 自带的 `claude`，只要出现任何 `claude` 二进制文件，镜像就会构建失败，因此每次工具调用都必须在这里运行。这里也没有 ripgrep：Grep 是内置的。
- `t3` 和 `paseo` 是装有真正的 T3 Code 服务器（0.1.7）或 Paseo 守护进程（0.15.3）的本地机器环境，通过各自的命令行客户端驱动。

| 测试套件 | 覆盖内容 |
|---|---|
| `cargo test` | 参数改写和调用方的工具限制；通过真正的 `sh` 执行的 ssh 命令引号处理和清理；环境变量允许列表；权限规则；中继（relay）的改写；套接字服务器；每个本地工具；SFTP 服务器的访问范围限制和写入规则，用户的链接只跟随到 Markdown 文件、且不会指回已经经过的文件夹，以及会话文件夹的路径改写；挂载在其服务器响应时的预热（warm start）；过期后批量校验用户内容，只复用路径和内容都匹配的文件，保持插件隐藏文件不可见，拒绝无效的摘要列表，不支持批量校验时回退到常规读取；位于真正的会话服务器前的近端（near end）：在变更使已知信息失效之前，利用这些信息响应查找；通过后写（write-behind）方式写入的会话记录（transcript），无论是新建还是恢复的，最终在本地机器上都与本地机器写入的内容完全一致；超过单次读取大小且在读取期间增长的会话记录仍会被完整获取；从开头读取的会话记录在其开头部分被读取后，通过 claude 打开的句柄被完整获取，每次只发出少量读取请求（不超过副本上限），只让该读取者自己的请求等待，并保持请求顺序；获取到的内容在 10 秒内响应之后的打开请求，被可能修改了该记录的请求丢弃，且只会成为该记录的副本，并且只有本地机器上文件内容相同时才会如此；获取期间发生在别处的变更、第二个读取者、需要自行获取的打开请求以及挂载结束；读取者打开后增长、被替换、被重命名覆盖或被删除的文件；超过获取上限的会话记录以后写方式追加，只保留其末尾，在末尾之前的写入和截断都与本地机器的结果一致；本地机器拒绝打开或拒绝写入的会话记录不会被保留，会话结束时仍在等待的写入会被报告；设置视图及其往返过程；exec 形式的 hook 不经 shell 运行，CwdChanged 和 FileChanged 在本地机器上触发，`CLAUDE_ENV_FILE` 传给本地 Bash；插件：选择哪份安装、为其 MCP server 命名并填入选项、选项的来源、清单视图、插件存储的路径转换；MCP 配置和批准；文件夹名称和路径映射；会话无需注册表即可发现彼此，按名称和 id 寻址，空闲通知，删除已结束运行的文件夹；按数字比较发行版版本，为每个文件查找 `SHA256SUMS` 条目，在 `+update` 替换构建产物后，会话使用的构建产物仍能提供计算其哈希时的原始字节；旧连接不再接收帧时重连仍然成功，每个未确认的帧在新连接上按顺序各到达一次；通过挂载打开命名管道立即失败，项目的设置文件也不例外；sshfs 或其服务进程死掉的挂载被卸载，剩余部分被停掉，插件命令不再等在服务进程已死的插件存储上；清扫会带走哪些残留进程和挂载（够老的 claudette 孤儿、已结束会话的进程组及其启动的服务进程）、保留哪些（活会话、手动启动的 sshfs、其他用户的），已结束运行留下的 macFUSE 挂载被带走，而用户在别处的 macFUSE 挂载和其他用户的挂载保留，进程列表失败或无法读懂时什么都不清扫，计划中的卸载在活的服务进程重新占用该目录后被放弃，以及一次真实清扫停掉已结束会话的 sshfs 和脱离其进程组的服务进程 |
| `tests/e2e/session` | 使用 T3 风格选项的 Agent SDK `query()`，通过 claudette 和 ssh 连接真正的 claude：工具路由、内置允许列表、权限模式和前缀规则、拒绝、计划模式、http、stdio 和进程内 MCP server、本地服务器的信息征询到达宿主的 `onElicitation` 且回答返回服务器、其根目录请求以本地文件夹回答、通过 `setMcpServers` 设置的远程 MCP server、经会话文件夹写入本地机器的会话记录、恢复、留在本地机器上的会话分支、中断、`--add-dir`、项目 skill、保存的“始终允许”、在本地机器上运行且 `transcript_path` 可读的项目 hook、用户的 skill、agent、设置和 hook 被传递而登录信息和凭据留在本地机器上、从本地机器其他位置链接进来的 skill 和命令文件夹、本地机器上已安装的插件默认启用且其 skill（选项已填入）、hook 和 MCP server 在本地机器上运行、保存在本地机器上的用户级“始终允许”、与不带约束的允许规则相对的 `Read(…)`/`Edit(…)` 拒绝和询问规则、本地机器命令中的设置 `env`、`additionalDirectories`、排除远程用户的配置、透传、doctor 在选择浏览器之前报告链接交给远程机器处理，以及没有终端时 `+setup --unanswered` 不询问任何问题并列出尚未回答的设置 |
| `tests/e2e/direct` | `claudette -p`：工具在本地机器上运行、通过 hook 实现 acceptEdits、未经批准不做编辑、T3 Code 读取仓库以生成文本、`--tools ""`、`--mcp-config` 服务器及其作为斜杠命令提供的提示词、本地 stdio 服务器的 stderr 不出现在终端中而写入日志、本地服务器的根目录和信息征询（无人可问时取消）、`.mcp.json` 批准、远程服务器的密钥不出现在命令行中、排除远程机器自身的服务器、`claude mcp add/list/get/remove` 写入 `~/.claude.json` 和 `.mcp.json`（不修改无法解析的 `~/.claude.json`）并报告每个服务器的健康状态、远程服务器（stdio 和 http）在远程机器上检查、`headersHelper` 的令牌到达本地 http 服务器且不出现在命令行中、通过本机回调用 `claude mcp login` 登录 OAuth 服务器、其工具调用携带令牌以及 `logout`、`claude plugin marketplace add` 和 `install` 使用本地机器路径写入本地机器的插件存储和设置、下一次会话加载插件、设置 `browser` 之前不改动 `$BROWSER` 和 `xdg-open`、设置之后远程服务器通过 `$BROWSER` 打开的链接经远程机器的 `127.0.0.1` 交接并在本地机器上经代理加载远程机器的 `localhost`、在代替 claudette 托管浏览器的程序中使用单独的浏览器配置文件（profile）、其 `user.js` 中的代理、远程 DNS 和 WebRTC 设置、远程机器的时区，以及声明本地机器 Linux 系统的虚构身份、拒绝指向其他主机的普通 `http:` 链接、`+browser` 在没有会话的情况下用该浏览器打开远程机器 `localhost` 上的页面、窗口关闭后随之结束、未选择浏览器时提示先选择、绕过代理连接的托管浏览器拿不到链接、托管浏览器不存在时什么也不打开、`browser = "installed"` 时链接在代替本地机器默认 Chromium 的程序（通过 `xdg-settings` 及其桌面项找到）中用它单独的配置文件打开，并经代理访问远程机器的 `localhost`、会话结束后代理随之停止、启动代理的会话结束后另一会话仍在运行时代理保留、最后一个会话结束时停止、会话和透传命令运行时不带 ssh 的变量、远程机器上的 `pbcopy` 和 `pbpaste` 使用本地机器的剪贴板、沙箱、恢复由 SDK 宿主（host）启动的会话、`--continue`、将远程机器早先的会话移至本地机器、清理 |
| `tests/e2e/agents` | 本地机器上会话之间的 ListAgents 和 SendMessage：本地版本替换 Claude Code 自带版本、列表显示项目和状态、消息在空闲的宿主会话中启动一轮并标明来自其他会话、`notify_when_idle`、不列出其他运行时文件夹中的会话和直接在远程机器上运行的会话；拒绝后台会话命令和 `--bg`，强制禁用 agent 团队和远程机器自身的 agent 视图 |
| `tests/e2e/interactive` | 伪终端中的 Claude Code 交互界面：信任提示、在本地机器上进行编辑和执行命令、退出、清理，以及 Claude Code 自带的 `/resume` 列表同时显示该会话和切换前由本地 claude 写入的会话；终端会话期间保存到用户设置中的 `/theme` 和权限规则，以内置名称写入本地机器的 `~/.claude/settings.json`，与本地机器已有的键并存，不修改远程机器自身的设置；`←` 和 `/bg` 不会在远程机器上启动后台服务；尚未选择链接打开位置时，终端会话先询问、保存回答后再启动 |
| `tests/e2e/helper` | 辅助程序（helper）只复制到远程机器一次并重复使用，一次运行结束后不留痕迹；首次运行在携带 3 MB 恢复会话记录的同时复制辅助程序；工具调用中途连接被切断的宿主会话仍能完成调用及回复；一个 `-p` 运行被停止（SIGSTOP）且连接被切断后恢复；本地机器始终未重新上线的会话在断开超时后于远程机器上结束并清理；消息送达跳过权限提示的会话；其他版本上传时清理不再使用的旧构建产物，但保留运行中会话持有的构建产物，会话结束后再将其清理；构建产物仍被删除时，会话的下一次工具调用被拒绝；远程机器上会话的 shell 被杀死后，那里不留 sshfs、挂载或运行文件；会话中途 sshfs 死掉的挂载在几秒内消失并给出提示；新会话停掉之前 claudette 会话在那里留下的进程，且不碰其他任何东西 |
| `tests/e2e/fixes` | 提供 Cron 工具；宿主会话级的“始终允许”涵盖某工具的其他路径，同时询问规则仍然有效 |
| `tests/t3` | T3 Code 运行一个线程，其 Bash、Write 和 Read 均在本地机器上运行，并在服务器重启后恢复该线程 |
| `tests/paseo` | Paseo 运行一个 agent，其命令和文件读取均在本地机器上运行，并在守护进程重启后恢复该 agent |

尚未覆盖：

- 使用 macOS 远程机器的完整会话。其 `sandbox-exec` 配置已单独检查过（钥匙串登录、Claude Code 的文件、封闭的主目录），但尚未在 macOS 上运行 sshfs（macFUSE 或 FUSE-T）。
- Claude Code 未记录在文档中的 `CLAUDE_SECURESTORAGE_CONFIG_DIR`，使每次运行专用的 Claude Code 文件夹能够共享登录。已在 Linux 上使用 2.1.319 检查；在 macOS 上，其作用仅根据 Claude Code 的代码判断，尚未测试。

<a id="playground"></a>
## 试验环境

`scripts/playground.sh` 提供一台远程机器，让你手动试用 claudette：即测试镜像中的 `remote` 容器，位于 `127.0.0.1:2222`，可以访问互联网。`up` 会为本机和容器构建 claudette、启动容器，并使用 `target/playground` 中的独立配置设置 ssh，因此既不读取也不修改 `~/.ssh`。构建 Linux 二进制文件需要 zig 和 cargo-zigbuild（参见 `scripts/build.sh`）。

```sh
scripts/playground.sh up
eval "$(scripts/playground.sh env)"            # 在当前 shell 中将 claudette 指向该环境
eval "$(scripts/playground.sh env mock)"       # 或者：同样的环境，但使用 mock API，无需登录
cd ~/some/project && claudette -p "hi"
```

`env` 输出 `CLAUDETTE_HOST`、`CLAUDETTE_SSH`，以及它构建的 `claudette` 的别名；`env mock` 还会添加让 Claude Code 使用 mock API 的变量。使用 mock 时，`scenario <id> '<steps>'` 可为包含 `[[scenario:<id>]]` 的提示词编排回复：每一步是一次工具调用（`{"tool": "Bash", "input": {…}}`）或一段文本，文本可以引用 `{{last_tool_result}}`。`ssh` 打开容器内的 shell，`down` 停止容器（`down -v` 还会删除登录信息和 ssh 密钥）。

`scripts/bench-sessions.py [counts…]` 会针对 playground 的 mock API 同时运行指定数量的 `-p` 会话（默认 1、2、4、8 个），每个会话使用独立的项目，执行一次 Read 和一次持续 3 秒的 Bash 调用。它会输出每个会话的耗时和两台机器上的内存峰值，Claude Code 自身的进程与 claudette 的进程分开统计。

<a id="development"></a>
## 开发

构建需要通过 rustup 安装的 Rust 1.88 或更高版本，以及 [zig](https://ziglang.org) 和 [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild)，后两者用于链接静态 Linux 构建产物：

```sh
brew install zig && cargo install --locked cargo-zigbuild
scripts/build.sh     # dist/claudette-{darwin,linux}-{arm64,x64}; macOS 构建产物需要在 Mac 上构建
cargo test           # 单元测试
scripts/test.sh      # 在容器中运行端到端测试（需要 Docker）
```

CI 会在 Linux 和 macOS 上运行单元测试，构建四种平台的产物，测试安装程序，并运行端到端测试。推送与 `Cargo.toml` 中版本号一致的标签（如 `v0.1.0`），就会发布包含构建产物及其 `SHA256SUMS` 的发行版，供安装脚本下载。

Pull request 必须通过 `cargo test` 和 `scripts/test.sh`。行为变更应附带能捕获该行为被破坏的测试：单元测试放在代码旁，`tests/e2e` 中的端到端测试则在容器内驱动真实的 Claude Code。请更新因变更而过时的文档，包括上面的覆盖范围表，以及 `docs/zh-CN` 中对应的中文版（README 对应 `README_zh-CN.md`）。请遵循所修改文件的风格。
