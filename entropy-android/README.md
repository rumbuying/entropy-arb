# Entropy 控制台 · Android APK

把现有的实盘 Web 功能打包成一个可直接安装的 Android App（原生 WebView 壳，零第三方依赖）。
底部导航 7 个标签等分铺满整行：

| 底部导航 | 对应页面 |
| --- | --- |
| 门户 | `/` 总控门户（全平台去重总权益、四引擎实时卡片） |
| 套利 | `/arb/` perp-arb-rs 控制台 |
| 网格 | `/grid/` perp-grid-rs 控制台 |
| 刷量 | `/vol/` perp-vol-rs 控制台 |
| 清算 | `/mev/` HyperEVM 闪电清算控制台 |
| 总账本 | `/ledger/` 日/月/年收益、复盘板、出入金、CSV 导出 |
| 通知 | `/ledger/notifications` Telegram 通知开关 |

功能本身没有任何改动或重写：App 只是把现有的响应式页面装进 WebView，数据依旧实时来自
`taoli.coinfetcher.xyz`（nginx Basic Auth 后面），页面自带的 5s / 30s 轮询、深色主题切换、
告警开关、CSV 导出等全部照常可用。

## 安装

- 要求：Android 8.0+（API 26）、可访问服务器。
- 方式一：`adb install -r dist/entropy-console-v1.0.3.apk`
- 方式二：把 `dist/entropy-console-v1.0.3.apk` 拷到手机，点开安装（需允许「安装未知来源应用」）。
- 已装过 1.0.0 / 1.0.1 可直接覆盖升级（同一签名，且旧版明文密码会自动迁移到 Android Keystore 加密存储）。
- APK 为自签名（v1/v2/v3 签名，证书指纹见 `apksigner verify --print-certs`），非应用商店分发。

## 首次使用

1. 打开 App 会弹出「连接设置」：
   - 服务器地址：默认 `https://taoli.coinfetcher.xyz`，可改成自己的域名或内网 `http://` 地址；
   - 用户名 / 密码：与浏览器访问控制台时相同的 nginx Basic Auth 凭据。
2. 「保存并重载」后即可看到门户；凭据只保存在本 App 的私有 SharedPreferences 中，不写入代码或资源。
3. `⚙` 可随时修改设置；`⟲` 或页面顶部下拉可刷新；`‹` 返回上一页；系统返回键先回退网页、连按两次退出。
4. 设置里可勾选「每 60 秒自动刷新」（页面自身已有轮询，通常不用开）；窄屏会自动缩小导航字号。
5. 总账本里的 CSV 导出会走系统下载管理器，带 Basic Auth 头，文件落在手机「下载」目录。

## 说明与排错

- **401 / 提示账号密码**：凭据不对或为空，点 `⚙` 重新填写。
- **403**：nginx 的 `$http_origin` 白名单只允许空 Origin 与 `https://taoli.coinfetcher.xyz`；
  换成自定义服务器地址时，需要把该地址加入 `/etc/nginx/conf.d/00-entropy-grid-origin-map.conf`。
  手机用蜂窝网络没有额外 IP 限制。
- **证书错误**：App 不会忽略 SSL 错误；请检查服务器证书与地址是否写成 `https://`。
- 页面里的绝对路径链接（`/arb/`、`/ledger/` 等）会在 App 内打开；外站链接交给系统浏览器。
- App 使用纯 Android SDK（android.webkit.WebView），无 AndroidX / Gradle / WebView 内核下载依赖；
  `android:usesCleartextTraffic="true"` 仅为了方便填内网 http 地址。

## 重新构建

```bash
./build.sh          # 产物 dist/entropy-console-v1.0.2.apk
python3 make_icons.py  # 可选：重新生成各密度启动图标
```

构建链：`aapt2` (compile/link) → `javac` → `d8` → `zip` 加入 classes.dex → `zipalign` → `apksigner`。
需要 `/opt/android-sdk` 的 `platforms/android-34`、`build-tools/34.0.0` 和 JDK 17。
首次构建会生成 `entropy-console.keystore`（已 gitignore）；**升级时请保留同一个 keystore**，
否则签名不一致，手机会要求先卸载旧版再安装。
