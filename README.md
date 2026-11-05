# baidupan-fuse

多网盘挂载工具,同一份代码两种形态:
**Linux/macOS** 是 FUSE 挂载(读写),**Windows** 是 OneDrive 式按需文件夹
(Cloud Files API:云图标占位、打开即下载、右键"始终保留在此设备"/"释放空间")。

当前后端:**百度网盘**、**联通云盘(wopan)**,CLI 加 `--backend baidu|wopan` 切换,
交互控制台用「1. 切换网盘」。切换只影响 CLI/控制台的默认网盘——
**凭据本来就按网盘分开存,两个盘可以同时登录、同时同步**(Windows 托盘
`bdfs tray` 自动把所有已登录的盘都挂上)。

- 百度走 [百度网盘开放平台](https://pan.baidu.com/union/doc/) REST API(基础网盘服务);
  联通走 Web 端(panservice.mail.wo.cn)dispatcher 协议,由
  [wopan-sdk-go](https://github.com/xhofe/wopan-sdk-go) 等逆向实现交叉验证而来
- `fuser` 实现用户态文件系统(Linux/macOS):Linux 纯 Rust 直连 `/dev/fuse`,无需 libfuse
- 读:目录浏览、`cat`/`cp` 拉取、`df` 查容量
- 写:改动先落本地暂存,close 时整文件传回网盘(百度官方三段式
  precreate → 4MB 分片 superfile2 → create,支持秒传;联通 8MB 分片直传);
  mkdir/改名/删除/截断都支持。要挡写挂载时加 `--read-only`(内核层 EROFS)
- Windows:Explorer 侧边栏出现「百度网盘」/「联通云盘」,文件默认是云图标占位符,
  双击按需下载,本地增删改改名自动回传网盘(防抖 + 失败退避重试);
  日常入口是系统托盘,登录授权和设置都在托盘弹出的 GUI 窗口里完成
  (百度 AppKey 授权码、联通手机短信验证码,两盘登录区同一窗口并排)
- 可部署到 Android 设备(实测中兴 F50 Pro 随身路由,root):网盘直接变成局域网
  SMB 共享,教程见 [docs/deploy-f50pro.md](docs/deploy-f50pro.md)

## 准备

- **百度**:到 [pan.baidu.com/union](https://pan.baidu.com/union/) 创建应用,拿到 **AppKey / SecretKey**。
  **重要限制**(见官方[权限与配额](https://pan.baidu.com/union/doc/%E4%BD%BF%E7%94%A8%E5%85%A5%E9%97%A8/%E6%9D%83%E9%99%90%E4%B8%8E%E9%85%8D%E9%A2%9D/)):
  未过审应用**接口频率 10 次/小时**、最多 10 个授权用户,且默认只能访问
  `/apps/<应用名>/` 目录;放开要提交上线审核
- **联通**:只要一个能收短信的手机号,无需申请应用

## 使用

二进制叫 `bdfs`。**新机器最简路径:直接裸跑 `bdfs`(不带子命令)进交互控制台**,
按菜单走完 切换网盘 → 登录 → 账号信息 → 挂载 → 开机自动挂载,参数都有提示和默认值:

```
════════════ bdfs ════════════
当前网盘:百度网盘  凭据:已保存  挂载:已挂载(/mnt/pan)  自启:百度✓ 联通✗
──────────────────────────────
  1. 切换网盘    当前:百度网盘,可在百度网盘/联通云盘之间切换
  2. 登录        填 AppKey/SecretKey,浏览器拿授权码
  3. 账号信息    验证登录、看容量
  4. 挂载        后台挂载,挂上就回来(启动控制台时也会自动挂载)
  5. 卸载
  6. 开机自动挂载 一处管理所有网盘的自启(不必切网盘)
  7. 取消自动挂载 全部网盘关闭并清理服务
  8. 设置        挂载点/根目录/块大小/并发/缓存/只读
  9. 传输进度    挂载进程正在/最近的下载与上传
  0. 退出
```

设置存 `~/.config/baidupan-fuse/settings.json`(总配置:当前网盘 + 各网盘各自的
挂载点/参数;联通默认挂 `/mnt/wopan`)。挂载进程实时把下载/上传进度写
`~/.config/baidupan-fuse/progress-{baidu,wopan}.json`(原子写、150ms 节流),
菜单「9. 传输进度」读它展示。脚本/自动化走子命令,`--backend` 选网盘:

```bash
# 百度登录:打印授权网址 → 浏览器登录百度并同意 → 页面显示授权码 → 粘贴回终端。
# 应用没开通设备码授权时要加 --code-mode(oob 授权码,10 分钟内有效、一次性)
bdfs login --app-key <AK> --app-secret <SK> --code-mode

# 联通登录:手机号收短信验证码,终端输入验证码
bdfs --backend wopan login --phone <手机号>
# 或手动粘 pan.wo.cn 抓包的 token(会没有自动续期,尽量用短信登录)
bdfs --backend wopan login --token <accessToken> --refresh-token <refreshToken>

bdfs info              # 验证 token(账号、会员类型、容量)
bdfs --backend wopan info
bdfs ls /              # 不挂载直接列目录(冒烟)
bdfs --backend wopan ls /

# 挂载(默认读写:写改动 close 时上传;16MB 块 / 单连接 / 缓存 128MB)。
# 参数全可省:省略的从 settings.json 里该网盘的设置读,显式给出的优先;要只读加 --read-only
bdfs mount --daemon          # 后台挂载:挂上就返回,日志 ~/.config/baidupan-fuse/log-baidu.txt
bdfs --backend wopan mount --daemon   # 联通同理;不加 --daemon 则前台跑(看实时日志用)

df -h /mnt/wopan          # 显示网盘容量即成功
cat /mnt/wopan/某文件.txt  # 触发 dlink + HTTP Range 下载
cp 本地文件 /mnt/wopan/    # close 时分片上传(进度也进 progress-wopan.json)
```

凭据都在 `~/.config/baidupan-fuse/` 下按网盘区分:百度 `config.json` + `token.json`,
联通 `wopan.json`。换新机器把对应文件 scp 过去免重新登录;但两台机器长期共用会
互相顶掉 refresh token(联通的 refresh token 每次续期都会轮换,尤其如此),
建议只在一处挂载。token 自动续期:百度 access 30 天 / refresh 10 年;
联通 access 约 7 天,失效时按 RSP_CODE 9999/1001 自动刷新重试一次。

常驻推荐控制台「6. 开机自动挂载」:**一处管理所有网盘**的自启,不必切网盘。
底层是一份 systemd 模板单元 + 按网盘启实例(`bdfs@baidu` / `bdfs@wopan`),
这是 systemd 管理"同一程序多实例"的标准形态(wg-quick@、openvpn-client@ 同款);
单个挂载崩了 systemd 单独拉起,互不影响。老版的 `bdfs.service` / `bdfs-wopan.service`
检测到会自动迁移。实例的 ExecStart 只有 `bdfs --backend <网盘> mount`——挂载参数
**不烤进服务**,启动时从 settings.json 实时读,「8. 设置」改完
`systemctl restart bdfs@<网盘>` 即生效。手写等效:

```ini
# /etc/systemd/system/bdfs@.service(%i = 网盘 id:baidu / wopan)
[Unit]
Description=bdfs FUSE 挂载(%i)
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/bdfs --backend %i mount
Environment=RUST_LOG=info
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
```

```bash
systemctl daemon-reload && systemctl enable --now bdfs@wopan
```

sudo 安装时还会给实例写个 drop-in(`bdfs@<盘>.service.d/10-home.conf`)把 `HOME`
指回安装者——systemd 服务没有 `HOME` 环境变量(rclone 官方文档明说的坑),
不指回去开机时进程读不到 `~/.config` 里的凭据。

卸载:`bdfs` 裸跑选 5(只杀当前网盘的挂载进程),或 `fusermount -u /mnt/wopan`
(进程退出时 AutoUnmount 也会自动摘掉挂载点)。覆盖升级二进制前先 `pkill -x bdfs`
(**别用 `pkill -f`**,会误杀带同样参数的 ssh 会话)。容器里挂载需要
`--device /dev/fuse --cap-add SYS_ADMIN`。

日志:`RUST_LOG=debug bdfs mount ...` 看每次 API 拉取,排查限频很有用。

## Windows:OneDrive 式按需文件夹

Windows 不走 FUSE,用系统的 **Cloud Files API(cldapi)**——和 OneDrive 同一套机制。
要求:Windows 10 1709+、同步根在 NTFS 盘、**无需管理员**(同步根注册进当前用户)。

新机器同样是裸跑 `bdfs` 进控制台,菜单按平台自动切换:

```
════════════ bdfs ════════════
当前网盘:百度网盘  凭据:已保存  同步:已注册(C:\Users\you\BaiduNetdisk)  自启:未配置
──────────────────────────────
  1. 切换网盘    当前:百度网盘,可在百度网盘/联通云盘之间切换
  2. 登录        百度填 AppKey/SecretKey 浏览器拿授权码;联通手机号收短信验证码
  3. 账号信息    验证登录、看容量
  4. 同步        启动按需文件夹,前台运行,Ctrl-C 退出
  5. 停止同步
  6. 开机自动同步(注册表 Run 键)
  7. 取消自动同步
  8. 设置        弹设置窗口(GUI):两盘登录区并排 + 同步参数
  9. 传输进度    同步进程正在/最近的下载与上传
  0. 退出
```

「4. 同步」= `bdfs sync`(可带参数指定同步根):注册同步根后前台常驻。
各网盘默认同步根不同(百度 `%USERPROFILE%\BaiduNetdisk`、联通 `%USERPROFILE%\Wopan`,
Explorer 侧边栏各自出现「百度网盘」「联通云盘」),**两个网盘可以同时同步**
(单实例互斥按网盘区分)。日常使用更省事的入口是**托盘**:`bdfs tray`
右下角常驻图标,**双盘同挂**——托盘给每个已登录的网盘各起一个同步子进程,
同时在线;管理中心里新登录的盘,托盘下个轮询周期(2s)自动挂上。
**左键单击/双击托盘图标 = 打开管理中心**;右键菜单 = 两个盘各自的开文件夹/
开关同步 / 开机自启勾选 / 管理中心 / 传输进度 / 退出,全程不用开终端;
同步进程的输出落在 `%APPDATA%\baidupan-fuse\sync-<网盘>.log`。
**桌面快捷方式指向 `bdfs tray`**:双击 = 打开已登录网盘的文件夹(OneDrive
语义——托盘没跑就顺手带起;已在跑就只开文件夹,不会报错闪退)。

**管理中心**(`bdfs manager`,托盘「管理中心」/单击托盘图标弹的就是它):
WebView2 渲染的 Fluent 风格主窗口(需 Edge WebView2 运行时,Win11 自带),
深浅色主题、总览 / 各盘详情 / 传输 / 日志 / 设置五个页面 + 登录向导(首次
打开未登录任何盘时自动弹出)。关键行为:

- **登录向导**:百度(AppKey/Secret → 浏览器授权码)与联通(手机短信)两条
  流程都在窗口里完成;换 token/发短信是**后台线程**,窗口不冻结(旧设置窗
  会阻塞最长 60s,这是它的替任理由)
- **盘详情**:验证连接查账号容量(手动触发,省 API 配额)、同步配置(同步根/
  远端根/缓存秒,保存后托盘自动重启同步生效)、日志/配置目录直达、
  注销登录、移除同步根
- **暂停/启动同步**发命名事件给托盘执行(park 语义);托盘不在场时管理窗口
  自己兜底拉起/停掉同步子进程
- 传输页读 progress 文件,任务级暂停/取消/排队按 v3 设计呈现(标 ○ 需开发,
  点了会提示);日志页合并双盘 sync 日志与 tray.log
- 单实例:第二次打开只是把已有窗口提到前台;关窗只关窗口,同步不受影响

老的原生设置窗口仍保留(`bdfs config`)作无 WebView2 环境的后备。

「管理中心」(同 `bdfs manager`)是 WebView2 主窗口:总览/盘详情/传输/日志/
设置 + 登录向导,两盘登录流程都在里面完成(见上一节);老的原生设置窗口
(`bdfs config`,托盘不再指向它)保留作后备,同样是**两个网盘的登录区
上下并排、都常驻可见**:

- **登录 · 百度网盘**区:填 AppKey/AppSecret(Secret 留空沿用已保存的)→
  「开始授权」自动打开浏览器,同意后把页面显示的授权码粘回窗口点「完成授权」
- **登录 · 联通云盘**区:填手机号 →「发送验证码」→ 短信收到后填进验证码框点
  「完成登录」,全程不用申请应用;抓包党可用命令行 `login --token`
- **同步设置**区:带「设置对象」下拉框(百度/联通)选改哪个盘那份参数——
  同步根(带「浏览…」选目录)/ 远端根目录 / 目录/直链缓存秒数;「保存」后
  正在跑的同步会**自动重启生效**(托盘每 2s 对 settings.json 做指纹),
  不用手动重启任何东西;保存**不动 backend**(控制台默认网盘仍由菜单
  「1. 切换网盘」管)

之后:

- 文件夹里的文件都是**云图标占位符**(不占磁盘),双击 = 整文件下载后打开,
  进度显示在资源管理器弹窗;`bdfs` 控制台「9. 传输进度」也能看
- 右键 **始终保留在此设备** = 后台全量下载(绿勾);右键 **释放空间** =
  删本地内容回云图标(没回传完的改动会被拒绝,防止丢数据)
- 本地新建/修改/改名/删除自动回传网盘(改动后 ~2s 防抖起传;失败按
  30s→1m→10m→30m→1h 退避重试,重启进程会启动脏扫补传)
- 单实例保护(按网盘):第二个同网盘的 `bdfs sync` 直接提示退出;菜单
  「5. 停止同步」或 Ctrl-C 优雅断开(**不注销**:进程不在时占位符仍可见,
  只是打不开);另一个网盘的同步不受影响
- 「6. 开机自动同步」写 HKCU Run 键,登录后**静默**启动**托盘**(--quiet,
  不弹文件夹;托盘再自动带起同步;把 exe 挪位置前先取消)

凭据在 `%APPDATA%\baidupan-fuse\`(和 Linux 的 `~/.config/baidupan-fuse/` 同构,
按网盘区分:百度 `config.json` + `token.json`,联通 `wopan.json`,都可以直接
拷贝过去免重新登录;同一网盘别在两台机器长期共用,会互相顶掉 refresh token)。

**Windows 专属边界**:

- **配额比 Linux 更敏感**:Explorer 浏览目录时元数据查询是连片的,目录列表缓存
  TTL 默认 **300s**(Linux 是 60s),别调小
- 已展开过的目录**不会自动刷新**(cldapi 枚举一次性语义):在别的设备上传到网盘的
  新文件,v1 里要重启同步进程才出现在已浏览过的目录里(没浏览过的目录浏览即拉新)
- 远端在别处被删/改名,v1 不回推本地(「本地为主」语义;双向对比回推列在路线里)
- `bdfs sync` 进程不在跑时:占位符可见、不能打开/水合;本地已全量下载的文件照常可用
- 同步根不能是磁盘根目录/系统目录;杀软实时扫描可能触发隐式下载(代价认了,
  拦它会把"始终保留在此设备"也误伤)
- 崩溃残留的注册可用菜单外命令清干净:`bdfs unregister`(本地文件原样保留)

## 编译

产物是静态二进制 `target/release/bdfs`(musl,目标机器零依赖)。

- Linux(推荐 musl 静态产物,部署无需依赖):
  ```bash
  cargo build --release --target aarch64-unknown-linux-musl   # 或 x86_64
  ```
- Windows:MSVC 工具链直接 `cargo build --release`(cldapi 绑定是纯 FFI,
  无系统 SDK 额外要求);产物 `target\release\bdfs.exe`。aarch64 Linux 交叉
  编译见 [docs/deploy-f50pro.md](docs/deploy-f50pro.md)(zigbuild)
- macOS:需要先装 [macFUSE](https://github.com/macos-fuse-t/macfuse)(kext)或 [FUSE-T](https://www.fuse-t.org/)(免 kext)
- 想用 Docker 一把梭(开发机无 Rust 环境时):
  ```bash
  docker run --rm -v $PWD:/work -v baidupan-cargo-cache:/usr/local/cargo/registry \
    -w /work rust:alpine cargo build --release
  # 产物 target/release/bdfs(x86_64-linux-musl),scp 到目标机即可
  ```

## 设计

```
src/
├─ pan/           多网盘抽象层
│  ├─ mod.rs      PanClient trait(list_dir/get_dlink/read_range/reader/upload/mkdir/
│  │              delete/mv/quota/account)+ NetFile/PanError/PanKind 统一模型;
│  │              各网盘凭据/暂存/进度文件都在配置目录下按网盘名区分
│  ├─ baidu.rs    百度客户端:OAuth 设备码登录/token 刷新、list、filemetas(dlink)、
│  │              Range 下载、quota;三段式上传(precreate/superfile2/create,秒传)、
│  │              mkdir/filemanager(delete/move);errno → PanError
│  └─ wopan/      联通客户端(逆向 Web 协议)
│     ├─ crypto.rs  AES-128-CBC + MD5 签名(密钥/IV 是逆向的固定值,有 openssl 对拍测试)
│     ├─ api.rs     dispatcher 信封构造/解析、时间/随机、文件类型码
│     └─ mod.rs     WopanClient:短信登录、token 轮换刷新、path→目录id 自愈映射、
│                  分页列表、GetDownloadUrlV2、8MB 分片直传、mkdir/move+rename/quota
├─ core.rs       平台无关内核(自 fs.rs 抽取):SharedClient 锁策略、Dir/DLink TTL 缓存、
│                Range 拉取重试、上传编排、本地↔远端路径映射;FUSE 和 cldapi 共用
├─ fs.rs         PanFs:fuser 的 Filesystem trait 实现(unix),后端无关。ino↔path 双向表、
│                目录/dlink TTL 缓存、块缓存+预读梯度;
│                写路径 = WriteSession 本地暂存 + close 时整文件上传
│                (写洞回填旧数据、覆盖/改名/删除/截断)
├─ settings.rs   总设置(settings.json):当前网盘 + 各网盘各自的挂载/同步参数
│                (unix ~/.config、Windows %APPDATA%),兼容读取老版单网盘扁平格式
├─ progress.rs   传输进度:常驻进程实时写 progress-<网盘>.json(原子写+节流),
│                下载分块和上传分片都走这套,控制台「9. 传输进度」读同一个文件
├─ menu/         交互控制台:裸跑进入。共享骨架(切换网盘/登录/账号信息/进度)
│                + 按平台菜单项(unix:挂载/卸载/systemd 自启;windows:同步/注册表自启)
├─ daemon.rs     后台挂载(unix):fork + setsid 出守护进程跑 mount2,父进程等挂载点
│                出现即返回(菜单 4 / 启动自动挂载 / mount --daemon 三处共用),
│                日志追加写 config 目录 log-<网盘>.txt
├─ win/          Windows 形态(Cloud Files API,全部 cfg(windows)):
│                mod.rs 同步根注册/生命周期/按网盘单实例互斥/停止事件;identity.rs 占位符
│                blob 编码(id/size/mtime);provider.rs SyncFilter 回调
│                (枚举/删除/改名/脱水);hydrate.rs 按需下载管线(并发限 3+取消);
│                syncback.rs 本地变更回传(watcher+防抖队列+退避重试+自触抑制);
│                tray.rs 系统托盘(双盘同挂:每盘一个同步子进程槽,
│                已登录自动拉起,秒退 park 防崩溃循环;左键单击开管理中心,
│                接收管理中心的启停命名事件);
│                manager.rs 管理中心(WebView2 + 内嵌 HTML:慢操作全走后台线程,
│                登录向导/盘详情/传输/日志,启停走托盘事件);
│                config_gui.rs 旧设置窗口(原生 Win32 对话框,保留作后备)
└─ main.rs       clap CLI:全局 --backend 选网盘;裸跑 → 控制台;
                 子命令 login / info / ls / mount(unix)、sync / tray / manager /
                 config / unregister(windows)
```

关键取舍:

- **路径协议 ↔ inode 协议**:网盘 API 是路径/各自 id,内核全是 inode,`fs.rs` 维护
  ino↔path 双向映射,inode 单调递增不复用。后端内部差异(百度按路径、联通按目录 id
  + 双 id 条目/内容标识)全部封进 `pan/` 的实现里,trait 表面只有路径 + 字符串 id
- **缓存是生命线**:内核一次 `ls -l` 触发几十个 lookup/getattr,不打缓存百度
  10 次/小时的配额秒光。目录列表默认缓存 60s,dlink 百度官方 8h 有效默认缓存
  30 分钟,联通时效更短默认 10 分钟
- **单线程串行**:mount2 默认单线程分发,天然限流(代价是大目录 readdir 阻塞其他操作,v1 接受)
- **读即 HTTP Range**:内核单次 read 上限 128KB,直接打 API 每次一个 HTTP 往返
  只有 ~160KB/s → 块缓存(16MB)+ 预读梯度,顺序读吞吐 ≈ CDN 单流速度
- **token 自愈**:快过期主动刷新;百度接口回 errno -6/111、联回 RSP_CODE
  9999/1001 时刷新重试一次;联通 refresh token 每次续期轮换,新值立即落盘
- **写 = 暂存 + close 时上传**:FUSE 的 write 是零散小包,直接打 API 不现实;
  改动全落本地暂存文件(config 目录 uploads-<网盘>/),close(flush)时整文件上传
  (百度分片 md5 三段式 + 秒传,联通 8MB 分片直传)。没有本地写缓存上限约束
  (暂存=文件大小),大文件会先占等量磁盘

## 已知边界(v1)

- 目录列表整目录翻页拉全,超大目录(万级文件)会连续多次 API 调用
- `find`(getattr/read 找元数据)依赖父目录缓存,远端文件在缓存期内被删仍会显示
- 错误映射只特判了 -9(ENOENT)/-7(EACCES),其余一律 EIO
- **顺序读吞吐 ~4-7MB/s**(SVIP 账号,随 CDN 节点波动;单流 curl 峰值见过 10-15MB/s):
  读策略三级——首读/seek 后直接拉请求窗口(秒回,不整块拉);连续顺序读升级成
  16MB 块缓存;确认流式(≥2MB)后放开预读 2 块。块大小 `--block-mb` 越大吞吐越高
  (实测 8MB≈4MB/s、16MB≈7MB/s、32MB 持平,连接爬坡摊薄)
- **并发是减速带**:实测"单长流"才是 SVIP 的高速通道,8 连接并发分块反而从
  7MB/s 掉到 2.3MB/s(CDN 对短促并发波浪限速)。`--parallel` 默认 1,留给实验
- CDN 实测怪癖(代码已处理):
  - **并发波浪会 403,顺序复用同一 dlink 没问题** → dlink 缓存 30 分钟,
    403 时弃缓存换新链自动重试
  - 下载请求不复用连接(`Connection: close`,同一 keep-alive 连接发第二个
    Range 会被 403)
  - 块数据短了会被内核当 EOF(文件看似截断)→ 拉取后校验长度,不等长报错重试
- API 实测与文档的差异(代码已兼容):filemetas 的返回数组字段名是 `info` 不是
  `list`;容量接口用 `/api/quota`(`xpan/nas?method=quota` 报 Param error);
  部分应用未开通设备码授权,`login --code-mode` 走 oob 授权码模式;
  **superfile2 只在 `d.pcs.baidu.com` 上有,`pan.baidu.com` 上是 404 页**;
  **空文件的 block_list 必须填 `[空串md5]`,填 `[]` 会报 errno=2**
- 写路径的边界:v1 是"整文件上传"不是增量——flush 时哪怕只改 1 字节也会
  把整个文件重传(百度 md5 对不上的分片才会真传,靠 precreate 的秒传/缺片机制
  省流量;联通无秒传,总是全量分片);上传失败的暂存文件保留在 uploads-<网盘>/
  供手动抢救;正在写的文件在 readdir 里要等上传完成才出现(lookup 能看到)
- 联通特有的边界(协议逆向所得,详见 docs/wopan-integration.md):
  - 上传后列表可见性有秒级延迟(实测最长 ~30s),上传完会等列表出现新条目,
    等不到不报错(条目 id 下次列目录自愈)
  - 下载直链对 Referer 敏感:空或 pan.wo.cn 放行,第三方拒绝;403 时弃链重取
  - 列表条目 type 出现过 "7"/"9" 等未知值,按"跳过 + 日志"处理
  - 短信登录用的 client(1001000035)和文件操作(1001000021)是两对凭据,别混用

## 路线

1. ✅ 只读挂载
2. ✅ 块级读缓存 + 预读梯度(160KB/s → 4-7MB/s,单流策略对齐 SVIP 高速通道)
3. ✅ 写支持:本地暂存 + close 时整文件上传(百度 precreate → superfile2 → create,
   覆盖/改名/删除/截断齐全,上传进度复用 progress 文件)
4. ✅ 多网盘:PanClient 抽象 + 联通云盘(短信登录/分片直传/容量账号),
   Linux/Windows 全平台可用(Windows 同步根/托盘/设置窗口都按网盘区分)
5. ✅ Windows 按需文件夹(Cloud Files API):云图标占位/双击水合(断点续传)/
   pin-unpin/本地增删改改名回传/脏扫兜底;FUSE 路径不受影响
6. ⬜ 远端改动回推(双向 fs_id/mtime 对比;Windows 已展开目录的重新枚举)
7. ⬜ macOS 打包验证(macFUSE / FUSE-T)
8. ⬜ 多网盘规模化(调研见 docs/multi-drive-research.md):PanClient 拆成
   核心 + 可选能力 trait(只读盘只实现 List/Link,学 AList 的最小驱动);
   配置注册表化(加盘不改 Config 结构);combine 式聚合挂载
   `bdfs mount-all`(一个守护进程一棵树,每盘一个顶层子目录)
