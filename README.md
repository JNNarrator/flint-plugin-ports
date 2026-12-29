# 端口与进程 · Flint 插件

谁占用了 `:3000`，以及现在是谁在吃 CPU 和内存。

- **搜索**：`端口` 打开工作台标签页；直接输入端口号（`3000`）或进程名（`node`）会列出匹配的监听端口，回车打开标签页并自动过滤。
- **视图**：三个筛选——`监听端口`、`进程`、`服务`。端口按端口号排序，进程按 CPU（Windows 上按内存）排序；服务列出当前用户 launchd 里的非 Apple 任务（含 `brew services`），运行中和已停止都在。
- **服务**：launchd / `brew services` 管理的进程被 `kill` 后会被自动拉起，所以这类行不提供「结束」，而是「停止 / 重启」：brew 服务走 `brew services stop|start|restart`，其他任务走 `launchctl bootout` / `bootstrap` / `kickstart`。本次会话里停掉的任务会以「已停止」留在列表里，可以直接再启动。
- **行操作**：点行（或回车）复制地址 / 命令行；`定位` 在 Finder / 资源管理器里选中程序（`.app` 会定位到应用包本身）；`降低优先级` 把该进程调到 `below`（点同一行再点一次变「恢复正常优先级」）；`结束` 需要再点一次确认（5 秒内），然后宿主发送 SIGTERM / `taskkill`。确认前会重新读一次进程表：进程如果在这几秒里退出了，会提示「已经不在了」并自动刷新，不会拿旧 PID 去 kill。
- **刷新**：重新读取 `lsof` + `ps`（macOS）或 `netstat` + `tasklist`（Windows）。输入变化时若数据超过 2 秒也会自动重读。

## 权限

| 能力 | 用途 |
| --- | --- |
| `ui.window` | 端口列表标签页 |
| `shell.exec` | 只读查询：`lsof`/`ps` 或 `netstat`/`tasklist`。首次使用会询问，选「始终允许」只问一次 |
| `process.kill` | 「结束」按钮；macOS 发 SIGTERM，Windows 调 `taskkill` |
| `process.set_priority` | 「降低优先级 / 恢复正常优先级」按钮（中风险，安装时授权） |
| `clipboard.write` | 复制地址 / 命令行 |

`process.kill` 不会结束 pid 0、1 或启动器自身——宿主直接拒绝。

## 为什么第一次打开要先点「开始扫描」

打开标签页的调用只有 3 秒预算，而第一次 `shell.exec` 要等你读完权限提示。所以首次打开先给一个提示和「开始扫描」按钮；授权一次之后，再打开就直接读数据。

## 构建

```bash
cargo test
cargo build --release
flint plugin pack .            # → dev.flint.ports-0.3.0.flintplugin
flint plugin install dev.flint.ports-0.3.0.flintplugin
```

## 数据来源

| 平台 | 端口 | 进程 |
| --- | --- | --- |
| macOS | `lsof -nP -iTCP -sTCP:LISTEN -Fpcn` | `ps -Ao pid=,pcpu=,rss=,ucomm=`（复制时再读该 pid 的完整命令行） |
| Windows | `netstat -ano -p TCP`（只取 LISTENING） | `tasklist /fo csv /nh` |

两个平台的解析器都有单元测试和固定输出样例，不需要真机也能覆盖格式。

## 发布

`git tag v<version> && git push origin v<version>` 触发 release workflow：macOS universal（arm64 + x86_64）与 Windows x86_64 各打一个 `.flintplugin`，并上传到 GitHub Release。也可以用 `workflow_dispatch` 对已有 tag 重新构建（`publish=false` 时只留 artifact，不动 release）。
