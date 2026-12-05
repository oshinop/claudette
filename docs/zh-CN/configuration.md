<a id="installation-and-configuration"></a>
# 安装与配置

[English](../configuration.md) · 简体中文

<a id="requirements"></a>
## 环境要求

远程机器需要：

- Claude Code 2.1.319 或更高版本，以及 POSIX shell；
- sshd，并且要允许 TCP 转发（`AllowTcpForwarding`，默认开启），经由它联网的[浏览器](usage.md#browsing-through-the-remote-machine)才能使用；
- 用于挂载项目的 `sshfs`：Linux 上的 `sshfs` 软件包（FUSE 3），或 macOS 上来自 [macFUSE](https://macfuse.github.io) 或 [FUSE-T](https://www.fuse-t.org) 的 sshfs；
- 沙箱，因为 claude 始终在沙箱中运行：Linux 上使用 bubblewrap（`bwrap`），macOS 上使用内置的 `sandbox-exec`；
- 用于盯住每个挂载的服务进程的 `pgrep`：Linux 上由 procps 提供，macOS 自带。

以上各项 claudette 都不会安装。会话发现缺少某一项时会停止并指出缺少什么，`claudette +doctor` 会说明缺少的每一项的用途。首次使用时，claudette 会将自身复制到远程机器的 `~/.claudette/bin`（参见[设计](design.md#the-helper)）。

本地机器需要能连接远程机器的 ssh。密钥、用户和端口写在 `~/.ssh/config` 中，有口令的密钥交给 agent 管理。只有从终端启动的运行在首次连接时，ssh 才可以要求输入，所以密码登录只在这种情况下可用。每次重连，以及不带终端的运行（[宿主](hosts.md)、脚本、守护进程），都会加上 `BatchMode=yes`，ssh 一要求输入就立即失败。在终端中运行一次 `ssh mini` 接受主机密钥，然后用 `ssh -o BatchMode=yes mini true` 检查。

<a id="install"></a>
## 安装

```sh
curl -fsSL https://raw.githubusercontent.com/oshinop/claudette/main/scripts/install.sh | CLAUDETTE_HOST=mini sh
```

脚本会从最新的 GitHub 发行版下载所有平台的构建产物，用该发行版的 `SHA256SUMS` 校验，将它们放入 `~/.local/share/claudette`，并将 `~/.local/bin/claudette` 链接到本地机器的构建产物。claudette 会从自身所在目录复制远程机器所需的构建产物，因此本地 Mac 连接 Linux 机器时，会使用该目录中的 `claudette-linux-arm64` 或 `-x64`。`CLAUDETTE_VERSION` 用于选择发行版（`v0.1.0`），`CLAUDETTE_DOWNLOAD_URL` 指定存放某个发行版文件的镜像地址，`CLAUDETTE_BIN_DIR` 和 `CLAUDETTE_LIB_DIR` 用于更改目录。

如果 `~/.config/claudette/config.toml` 还不存在，脚本会把你通过变量提供的每项[设置](#configure)（例如 `CLAUDETTE_HOST` 或 `CLAUDETTE_DETACH_TIMEOUT`）写进去；已有的文件保持不变。变量要放在管道之后的 `sh` 上，放在 `curl` 上的变量传不到脚本。在终端中，脚本随后会询问尚未回答的[设置](#configure)问题。

<a id="update"></a>
### 更新

```sh
claudette +update            # 最新发行版
claudette +update 0.1.0      # 指定发行版，也可以是旧版本
```

`+update` 会下载该发行版所有平台的构建产物，并在安装前用其 `SHA256SUMS` 校验。它适用于脚本安装的版本（构建产物命名为 `claudette-<platform>`）。设置了 `CLAUDETTE_DOWNLOAD_URL` 时，它安装镜像中的发行版，不接受版本参数。重新运行安装脚本的效果相同。在终端中，新发行版随后会询问它新增且尚未回答的设置问题。

已在运行的会话会用启动时的构建产物运行到结束。远程机器会在下一次会话时获得新的构建产物（参见[设计](design.md#the-helper)）。

在终端中运行 `+update` 以外的 claudette 自身命令时，如果有更新的发行版，会在末尾显示一行提示。每个命令都会查询 GitHub，最多等待 2 秒。`claude` 会话和脚本不会查询。

如果要自行构建，需要通过 rustup 安装的 Rust、zig 和 cargo-zigbuild（参见[开发](testing.md#development)）：

```sh
scripts/build.sh     # dist/claudette-{darwin-arm64,darwin-x64,linux-arm64,linux-x64}
```

macOS 的构建产物需要在 Mac 上构建。与安装脚本一样，将所有构建产物放在同一个目录中。

要将它用作 `claude`，请在 `PATH` 中排在其他所有 `claude` 之前的目录中，以该名称创建链接。claudette 会沿链接找到其他构建产物。它绝不会运行本地的 `claude`，因此本地机器可以不装 Claude Code。如果本地机器上也有 Claude Code 的原生安装，请将链接放在更靠前的目录中：原生安装的更新程序会重写 `~/.local/bin/claude`。

```sh
ln -s ~/.local/bin/claudette ~/bin/claude
```

<a id="configure"></a>
## 配置

设置保存在 `~/.config/claudette/config.toml` 中。其中两项需要你来选择：`host`，即远程机器；`browser`，即它的链接在哪里打开。`claudette +setup` 会询问这两项；在终端中启动会话时，还没选的那项也会先被询问。其他设置都是可选的：

```toml
host = "mini"                                  # 远程机器的地址
browser = "managed"                            # 远程机器的链接在哪里打开
# ssh = ["ssh", "-o", "ProxyJump=bastion"]     # 代替默认的 ssh（默认共用一个连接）
# detach_timeout = "30m"
# forward_env = ["AWS_REGION", "AWS_PROFILE"]
# forward_claude_env = false
# log = "/tmp/claudette.log"
# prefix = "::"
```

然后运行 `claudette +doctor`。每项设置也可以来自以 `CLAUDETTE_` 开头、键名大写的变量，例如 `CLAUDETTE_HOST` 或 `CLAUDETTE_DETACH_TIMEOUT`。变量优先于配置文件，适合只在某个 shell 中使用，或用于 T3 Code 等[宿主](hosts.md)中的某个提供程序。变量以字符串形式接受相同的值：`ssh` 的各项用空格分隔，`forward_env` 的各项用逗号分隔，`forward_claude_env` 用 `1` 或 `0`。claudette 会拒绝文件中它不认识的键。它自己的命令和消息跟随系统语言（`LC_ALL`、`LC_MESSAGES` 或 `LANG`），有英文和简体中文两种。

| 设置 | 含义 |
|---|---|
| `host` | 远程机器的地址：主机名或 IP 地址、`user@host`、`ssh://user@host:port` URL，或 `~/.ssh/config` 中的别名。URL 不携带密钥或其他选项；这些应放在 `~/.ssh/config` 或 `ssh` 设置中。 |
| `browser` | 哪个浏览器经由远程机器联网，供 `+browser` 和远程机器打开的链接使用（参见[浏览](usage.md#browsing-through-the-remote-machine)）：`"managed"`，claudette 的托管浏览器，为每台远程机器向网站呈现一台有自己指纹的普通电脑；`"installed"`，你的默认浏览器，每台远程机器各用一个单独的浏览器配置文件（profile）；或 `"none"`，把链接交给远程机器处理，不设置时也是如此。选择托管浏览器时，`claudette +setup` 会下载它；如果手动设置为 `"managed"`，也要运行一次 `+setup`。 |
| `ssh` | ssh 命令及选项，可以是列表或字符串。默认情况下，会话共享一个连接，保留 10 分钟（`ControlMaster`）；设置此项后，每个会话各自建立连接。这些选项排在 claudette 的选项之前，且 ssh 采用遇到的第一个值，因此这里的 `-o BatchMode=no` 会覆盖 claudette 的设置；`~/.ssh/config` 中的 `BatchMode` 行则不会。 |
| `detach_timeout` | 远程机器等待本地机器重连的时长，超过后会停止远程 claude：可以是秒数，或 `"90s"`、`"30m"`、`"12h"`（默认 `"12h"`）。 |
| `remote_claude` | 远程机器上的 claude 命令（默认 `claude`；其 PATH 包含 `~/.local/bin`）。 |
| `forward_claude_env` | 是否将本地机器上设置的 Claude Code 自身的变量传给远程 claude（默认 `true`）。包括 `ANTHROPIC_*`、`CLAUDE_*`、`DISABLE_*`、`ENABLE_*`、`MCP_*` 和 `VERTEX_REGION_*` 变量，Claude Code 的其他变量（如 `MAX_THINKING_TOKENS`、`API_TIMEOUT_MS` 和 `DO_NOT_TRACK`），以及它读取的凭据：`ANTHROPIC_API_KEY`、`ANTHROPIC_AUTH_TOKEN`、`CLAUDE_CODE_OAUTH_TOKEN`（连同刷新令牌和作用域）、Foundry、AWS 和 Bedrock 的密钥，以及 `MCP_CLIENT_SECRET`。提供商和端点设置（`ANTHROPIC_BASE_URL`、`CLAUDE_CODE_USE_*`，以及 Bedrock、Vertex 和 Foundry 设置）按原样传递，因此远程 claude 会像本地 claude 一样，使用你在本地机器上设置的提供商、端点和凭据；远程机器必须能够访问该端点。不会转发的有：指向本地机器上文件或目录的变量（`CLAUDE_CONFIG_DIR`、`CLAUDE_CODE_TMPDIR`、mTLS 密钥和证书等）、本地机器上的 claude 为其子进程设置的变量（`CLAUDE_CODE_SESSION_ID`、消息传递令牌等），以及这些变量族中的其他密钥和令牌，例如某个服务器的 `MCP_*_TOKEN`。设置文件中的 `env` 也按相同方式传递，但其中的凭据除外；凭据会与本地机器的其余登录信息（`apiKeyHelper` 等）一起留在本地机器上。 |
| `forward_env` | 额外传给远程 claude 的变量，不论变量是什么，也不论是否开启 `forward_claude_env`：例如 Bedrock 使用的 `["AWS_REGION", "AWS_PROFILE"]`，或 `["GITHUB_TOKEN"]`。转发的值绝不会出现在远程命令行上，避免被远程机器的其他用户读取（参见[设计](design.md#the-helper)）。 |
| `log` | claudette 追加写入的文件：claudette 与 claude 之间的每条消息、远程 claude 请求的每个文件，以及本地机器上的 MCP 服务器写到 stderr 的内容。它包含提示词、文件内容和转发变量的值。 |
| `prefix` | claudette 自身命令的标记（默认 `+`，例如 `claudette +doctor`）。只要第一个参数以它开头，就会交给 claudette 处理，因此应选择不会出现在提示词开头的内容。不允许使用以 `-` 开头的前缀。 |
