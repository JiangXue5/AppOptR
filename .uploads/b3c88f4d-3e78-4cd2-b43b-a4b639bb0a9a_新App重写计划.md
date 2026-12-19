# 本地阅读 App 重写计划（Rust 核心 + Compose 前端）

## 0. 目标与原则

- 单人自用、离线优先、无广告、无会员、无支付、无社区。
- 不因为是自用就把功能砍半：页面、状态、设置、手势、下载、缓存、备份都按成熟大厂阅读类 App 的标准做全。
- 轻量、高效：功能做全，但不引入重框架、不搭服务端、不写多余平台层。
- 所有业务逻辑、网络、签名、解码、解析、缓存、下载、数据库、备份用 Rust。
- 前端用 Kotlin + Jetpack Compose，只负责展示、手势、排版绘制和系统交互。
- 解码/内容获取做成可替换策略；接口或编码规则变化时只换 Rust 策略，不动 UI 和数据层。
- 按工程规范开发，但只保留对单人项目真正有用的规范。
- 自用优先，不做过度防御：不做多用户/权限体系、反调试、完整性校验、证书锁定、编码备份、截屏保护等额外安全设计；只保留系统必须的权限与基本错误处理。

## 1. 功能范围

### 1.1 整个 App 的功能

#### 启动与引导
- 启动页、首启引导（导入 token / 选源 / 基础设置）
- 启动时恢复上次阅读位置，可从首页「继续阅读」直达
- 账号失效、域名不可用、策略失败的明确提示和修复入口

#### 首页 / 发现
- 推荐流、分类、排行榜（日/周/月/总榜，按源支持为准）
- 最新章节/更新榜、完结等筛选
- 搜索入口、搜索历史、热门搜索词
- 继续阅读横条、书架快捷入口
- 下拉刷新、分页加载、骨架屏、空态、错误重试
- 首页数据本地缓存，弱网先展示缓存

#### 搜索
- 漫画/小说分组结果
- 搜索历史、清空历史、热门搜索
- 按类型、分类、状态筛选（源支持时）
- 结果分页加载、无结果推荐词

#### 详情页
- 封面、标题、作者、分类标签、状态（连载/完结）
- 字数/章节数/更新时间、简介展开收起
- 开始阅读/继续阅读、加入书架、缓存下载
- 目录入口、最新章节
- 相关推荐/同类作品
- 收藏、分享/导出（本地导出，不做社交分享依赖）

#### 目录
- 正序/倒序、章节目录、已读/未读/已下载标记
- 章节跳转、章节多选下载、整本下载
- 目录内搜索（本地已加载章节）

#### 书架
- 网格/列表视图、封面、标题、阅读进度
- 最近阅读、更新时间排序，置顶/置底
- 分组/标签、批量管理、删除
- 更新检查：打开 App 时/手动检查书架新章节并显示更新数角标（不做后台常驻轮询与推送）
- 导入导出书架（本地文件）

#### 阅读历史
- 按时间排序、按书籍聚合、继续阅读
- 单条删除、清空、按书删除

#### 阅读统计
- 每次阅读的时长、页数/字数、书籍与章节记录（`reading_session`）
- 周/月/年汇总、连续阅读天数、阅读足迹热力图
- 全书阅读进度、已读章节统计
- 仅本地计算与展示，不上传

#### 下载与离线
- 整本/多选章节/单章下载
- 任务队列、暂停、继续、取消、重试、失败原因
- 仅 WiFi 下载开关、并发数设置、存储占用显示
- 下载进度通知（前台服务）
- 离线列表、断网直接读本地缓存
- 单章/整本导出（TXT/图片/打包），缓存清理策略

#### 账号与内容源
- 导入/更新 token、查看账号状态（只做单人，不做注册社区）
- 接口域名自动获取/手动指定/延迟测试/切换、IPv4 优先解析并自动回退（本机网络曾出现 IPv6 不可达）
- 网络诊断：节点/域名延迟测试；HTTP/SOCKS5 代理与 DoH 作为可选高级设置，默认关闭，仅网络异常时启用
- 当前内容策略状态、最近错误、原始响应调试开关
- 登录失效时提示重新导入 token

#### 设置
- 阅读默认设置（漫画/小说分开）
- 外观：跟随系统/浅色/深色、主题色、Material You 动态取色（Android 12+，可选）
- 缓存上限、清理缓存、清理进度
- 下载设置、网络超时/重试
- 备份与恢复（设置、书架、进度、书签、下载记录）
- 诊断日志：脱敏、导出、关闭
- 关于、版本、开源许可

#### 本地导入（扩展源）
- 本地 TXT/EPUB/CBZ/ZIP/图片文件夹导入
- 编码识别、章节拆分、本地漫画分页
- 与在线书统一进书架、阅读器、进度、备份

#### 系统与体验
- Edge-to-edge 全面屏、系统返回手势
- 适配竖屏/横屏/平板/折叠屏（响应式布局）
- 无障碍标签、字体缩放、触摸目标、对比度
- 触感反馈（选项）、过渡动画
- 系统分享接收（文本/图片/文件导入）——可选

### 1.2 漫画阅读器（按成熟阅读 App 标准）

#### 阅读模式
- 纵向连续滚动（条漫/长图）
- 跨章无缝连读：纵向滑到章末自动接下一章，可回上一章；记录实际章节内滚动位置
- 横向翻页（单页）
- 双页模式（横屏/平板，可选）
- 适应宽度 / 适应高度 / 原始尺寸（缩放基准）
- 阅读方向：左到右 / 右到左（日漫）

#### 手势与操作
- 单击中部显隐工具栏
- 单击左右区域翻页（可配置）
- 双击放大/还原
- 双指缩放、拖动平移
- 音量键翻页（可配置）
- 长按识别/保存图片（本地）
- 返回手势退出阅读器或确认

#### 工具栏与阅读状态
- 顶部：返回、漫画名、章节名、收藏
- 底部：进度条、页码 x/y、章节切换、目录、设置
- 工具栏自动隐藏，锁定防误触
- 亮度调节（应用内独立亮度）
- 屏幕常亮
- 沉浸式全屏、显示状态栏开关
- 屏幕方向锁定：跟随系统/竖屏/横屏
- 章节结束页：下一章/上一章/回目录；可选自动进入下一章

#### 章节与目录
- 目录抽屉、当前章节高亮
- 上一章/下一章
- 预加载下一章
- 当前章节缓存、已读标记

#### 图片引擎
- 先缩略/模糊占位后全图渐进显示
- 当前页前后各预取 N 页（可配）
- 单页失败重试、整章重试
- 内存缓存 + 磁盘缓存两层
- 按屏幕宽度降采样，长图分段解码，防 OOM
- 图片质量/清晰度选项（源支持时，如低/中/高）
- 省流量模式（仅 WiFi 预取/下载）
- 缓存清理不影响已下载内容

#### 记录与收藏
- 精确进度（章节+页）
- 书签页、收藏漫画、已读章节
- 阅读历史记录
- 断点续读、进度与备份同步

### 1.3 小说阅读器（按成熟阅读 App 标准）

#### 阅读模式
- 横向分页阅读（覆盖/平移/淡入）
- 纵向滚动阅读
- 跨章连续滚动：章末自动接下一章，回上一章保留原位置
- 无动画翻页
- 日夜间自动切换（可选按时段或跟随系统）

#### 排版设置
- 字体：系统字体 + 导入 TTF/OTF
- 字号、字重
- 行距、段距、首行缩进、字间距
- 页边距（上/下/左/右）
- 对齐方式：左对齐/两端对齐
- 主题：纸白、护眼、羊皮、夜间、纯黑、自定义背景色/文字色
- 背景图片（可选）
- 简繁转换：本地词表，可关闭
- 亮度调节、蓝光过滤/暖色模式
- 屏幕常亮
- 全屏沉浸、显示时间/电量/页码
- 排版实时预览，修改立即应用全章

#### 手势与按键
- 单击中部显隐工具栏
- 单击左右区域翻页
- 左右滑动翻页
- 音量键翻页
- 长按选择文本（复制、标注、搜索书内、分享导出）

#### 章节与导航
- 目录抽屉、章节跳转
- 上一章/下一章
- 章节内进度条、本章页码/总页数、全书百分比
- 章节标题页眉/页脚
- 章节缓存、自动预取后续 N 章
- 缓存失败继续显示当前章，不阻塞阅读

#### 记录、书签与标注
- 精确进度（章节+字符/页）
- 书签、书签列表
- 划线高亮、笔记（本地）、标注列表
- 阅读历史、已读书章
- 书内搜索（标题+已缓存/已下载正文）
- 自动翻页/定时滚动（按设定速度）

#### 朗读（轻量可选）
- 调用系统 TTS 朗读当前章/从当前位置
- 语速、音色（系统支持范围）
- 朗读高亮、暂停/继续
- 不引入在线语音服务

#### 其它
- 章节字数、阅读时长统计（本地）
- 夜间自动降亮度
- 字体回退策略，避免缺字
- 超长章节分段渲染，不卡顿
- 章节内插图：内联显示，可点击缩放（源有图时）

## 2. 不做

- 会员、广告、支付、充值、评论、弹幕
- 多人社区、发帖、关注、私信、用户主页
- 视频、有声书、直播、语音房
- 云同步、多端登录、多用户
- 独立服务端
- 通用插件 SDK、脚本热加载、远程代码下发
- PDF、7Z/CB7/编码压缩包、OCR、AI 翻译与改写
- 后台定时追更、推送通知
- 桌面/TV/墨水屏专用版
- 完整 CI/CD 平台与微服务

## 3. 架构

```
android-app（单个 Gradle 模块 :app，内部按包分层）
  shell          导航、主题、通用组件
  feature/       首页、搜索、详情、书架、历史、下载、设置
  feature/reader/{core,comic,novel}
        │ UniFFI（DTO + 异步 + 进度回调 + 取消）
hhlz-core（单个 Rust crate，内部模块强制分层）
  model          纯模型 Kind、trait、错误类型
  codec          MD5 签名、AES-CBC/ECB、Base64、zlib、图片头
  protocol       请求、响应解码、域名配置、错误码
  source/comic   漫画抓取、URL 模板推断、尺寸探测
  source/novel   小说正文提取、缓存、降级
  library        书架/进度/历史/书签/标注/搜索（共享逻辑）
  storage        SQLite、磁盘缓存/LRU、空间统计
  transfer       统一预取/下载队列、并发、取消、断点、进度
  backup         本地备份导出/导入
  importer       本地 TXT/EPUB/CBZ 导入
  ffi            UniFFI 导出
```

### 模块合并准则（尽量少模块）

只有满足以下条件才合并：生命周期相同、数据模型相同、UI/流程有 70% 以上重合、以后会一起修改。以下情况必须各自实现：业务规则不同、失败语义不同、强行合并需要大量 `if kind`。

| 候选功能 | 决策 | 说明与风险 |
|---|---|---|
| App 壳、主题、通用组件、列表/卡片/加载/错误态 | 共用一套 | 零业务差异，风险低 |
| 书籍模型、SQLite、进度、历史、书架、书签、标注 | 共用 `library` + `storage` | 用 `kind + source_id + book_id` 统一建模；少量字段设可空或 metadata，风险低 |
| 首页/搜索/详情/目录/书架/历史/下载/设置页面 | 共用页面框架，按 `kind` 驱动 | 差异用插槽或小 adapter；若某页出现大量按类型分支才拆出专用组件 |
| 阅读器壳：工具栏、手势路由、导航、进度、设置面板 | 共用 `reader/core` | 风险低，收益大 |
| 漫画/小说抓取与解析 | 不合并，放 `source/comic`、`source/novel` | 接口相似但协议、失败方式完全不同；强行合并风险高、收益低 |
| 预取/下载引擎 | 共用 `transfer` | 统一成“任务列表 + 进度/取消/断点”；漫画任务项是图片，小说是章节正文 |
| 编码、签名、压缩、图片头解析 | 共用 `codec` | 风险低 |
| FFI | 单一 UniFFI 出口，DTO 带 kind | 内容用 enum（Text / Pages），避免拆多套桥接 |
| 设置存储 | 一张 settings 表 + 命名空间 key | 界面控件共用；漫画/小说专属设置各自 struct |
| 本地导入 | 共用归档/编码工具，解析器分开 | EPUB/TXT 与 CBZ/ZIP 规则不同，不强行一个 parser |
| 图片解码/缩放/Canvas vs 文本分页排版 | 不共用 | 领域不同，强行抽象只会增加复杂度 |
| TTS、自动翻页、高亮笔记 | 小说专属，不共用 | 漫画没有对应功能，放基底会变空实现 |
| 备份/恢复 | 共用 | 直接按表导出，低风险 |

结论：Rust 由一个 crate 内的清晰模块构成，Android 只保留一个 `:app` 模块；靠包边界、可见性和接口约束分层，不靠增加 Gradle/Cargo 模块数量。等到编译变慢或边界真的混乱时再拆。

### 边界规则
- UI 不出现 key、token、签名算法、URL 拼接规则。
- Rust 不依赖 Python、不调用 shell。
- `domain` 不依赖 Android。
- 网络/解码错误统一为 Rust 错误枚举，UI 只按类型展示。
- 图片：Rust 下载→解码→原子写缓存；UI 只读取本地缓存文件显示。
- 文本分页与绘制属前端展示；章节抓取、正文拼装、缓存与状态属 Rust。
- 所有列表分页、预取、下载由 Rust 调度，UI 不重复发请求。
- 多源标识：`BookRef = { source_id, kind, book_id }`；所有进度/历史/书签/缓存/下载/统计表都带 `source_id`，避免不同来源 ID 冲突。本地导入内置为一个 `local` 源，也走 `ContentSource`/解析器接口。

### 并发与系统集成
- Rus tokio；图片预取 4~8 并发，下载 2~3 并发，全部可取消。
- 下载使用 Foreground Service（`foregroundServiceType="dataSync"`，Android 14+ 声明 `FOREGROUND_SERVICE_DATA_SYNC`，Android 13+ 运行时申请 `POST_NOTIFICATIONS`），`startForeground` 在启动后 5 秒内调用；任务状态持久化到 SQLite，进程被杀后恢复，完成后停止服务；UI 关闭不丢任务。
- 重试/延迟任务用 WorkManager（可设 WiFi/充电约束）；不做常驻轮询，后台只保留用户主动发起的下载。
- 预取任务有优先级：当前章 > 前后页 > 下一章 > 下载。
- 退到后台释放 Decoder/Bitmap 内存，保留磁盘与数据库状态。

## 4. 内容源、解码器与统一接入接口

### 4.1 扩展接口（为后续新源、新解码方式预留）
```rust
/// 一个内容源只实现这一个 trait；书架/搜索/阅读器/下载/FFI 不感知具体源。
trait ContentSource: Send + Sync {
    fn id(&self) -> SourceId;
    fn capabilities(&self) -> SourceCapabilities; // 支持的类型/搜索/排行/登录/token
    fn supports(&self, kind: BookKind) -> bool;
    async fn search(&self, q: &SearchQuery) -> Result<Page<BookSummary>>;
    async fn detail(&self, book: &BookRef) -> Result<BookDetail>;
    async fn catalog(&self, book: &BookRef) -> Result<Vec<ChapterRef>>;
    async fn chapter(&self, ch: &ChapterRef) -> Result<RawChapter>;
}

/// 源内解析策略：可随接口/模板变化替换
trait ComicPageResolver {
    async fn resolve(&self, chapter: &ChapterContext) -> Result<Vec<PageRef>>;
}
trait NovelTextResolver {
    async fn resolve(&self, chapter: &NovelChapterContext) -> Result<String>;
}

/// 解码器：无状态纯函数 + 配置；可给 API/图片/文本/播放列表/分片共用
trait ContentDecoder: Send + Sync {
    fn id(&self) -> DecoderId;
    fn decode(&self, input: &[u8], ctx: &DecodeContext) -> Result<Vec<u8>>;
}
enum DecodeKind { Api, Image, Text, Playlist, Segment }

/// 编译期静态注册：新增源/解码器只在这里登记，不搞远程插件/脚本热加载
struct SourceRegistry { /* map<SourceId, Arc<dyn ContentSource>> */ }
struct DecoderRegistry { /* map<DecoderId, Arc<dyn ContentDecoder>> */ }

impl SourceRegistry {
    fn register(&mut self, source: Arc<dyn ContentSource>);
    fn get(&self, id: SourceId) -> Option<Arc<dyn ContentSource>>;
}
impl DecoderRegistry {
    fn register(&mut self, decoder: Arc<dyn ContentDecoder>);
    fn decode(&self, id: DecoderId, input: &[u8], ctx: &DecodeContext) -> Result<Vec<u8>>;
}
```

### 4.2 统一写入接口（源与解码器不得直接写库/写文件）
```rust
trait LibraryStore {
    fn upsert_book(&self, book: &BookDetail) -> Result<()>;
    fn upsert_chapters(&self, source: SourceId, book: &BookRef, chapters: &[ChapterRef]) -> Result<()>;
    fn save_chapter_content(&self, ch: &ChapterRef, content: &ChapterContent) -> Result<()>;
    fn save_page(&self, ch: &ChapterRef, page: PageIndex, data: &[u8]) -> Result<PathBuf>;
    fn update_progress(&self, p: &Progress) -> Result<()>;
    fn record_session(&self, s: &ReadingSession) -> Result<()>;
}
trait ContentWriter {
    /// temp → fsync → rename；自动算 hash、入库元数据、返回只读本地路径
    fn write_atomic(&self, target: &ContentTarget, bytes: &[u8]) -> Result<WrittenContent>;
}
```
- 所有源/解码/下载/缓存/本地导入共用 `ContentWriter` 与 `LibraryStore`；UI 只读本地文件与统一 DTO。
- 写入路径唯一：`Source → RawChapter → Resolver/Decoder → LibraryStore/ContentWriter`，禁止在源实现里拼 SQL 或直接写文件。
- 新增源：实现 `ContentSource`（必要时加自己的 Resolver）→ 在 `SourceRegistry` 注册 → 补固定样本测试；`BookRef` 必带 `source_id`，UI/数据库/下载/备份无需改动。可选用 Cargo feature 编译，未启用源不进包体。
- 新增解码：实现 `ContentDecoder` → 在 `DecoderRegistry` 注册 → 策略配置引用 `decoder_id` + 参数（key/iv 等）→ 加测试向量；业务代码不写 if/else 算法分支。
- 源能力缺省（如不支持排行/搜索）由 `SourceCapabilities` 驱动 UI 隐藏或降级，不做空实现。
- 注册表在 `AppCore::new` 中一次性构建；不提供脚本热加载/远程插件/动态下发代码。

### 4.3 策略管理
- 每种内容有多个策略：`strategy_id` + 版本 + 优先级 + 配置参数（可含 `decoder_id`）。
- 失败按错误类型决定是否回退：解析失败回退下一策略，网络失败重试，解码失败不重复同一策略。
- 常见变化（key/iv、字段名、URL 规则、域名）优先改配置参数，不改代码。
- 复杂变化只改对应 Rust 策略或 `ContentDecoder` 实现，并补固定测试向量。
- 设置页可查看当前策略、最近错误、强制切换策略、测试域名延迟。
- 可选保留最近 N 条原始响应（默认关，不含 token/正文）。
- 测试向量库：真实编码样本 → 期望明文/URL/图片哈希；每次改策略必须通过。

## 5. UI/UX 方案

### 技术栈
- Kotlin + Jetpack Compose + Material 3
- Navigation Compose
- Coil 加载本地缓存图片，按尺寸降采样
- ViewModel + 单向数据流；手工依赖注入，不引入重框架
- 不使用 XML 布局

### 视觉
- 简洁、留白充足、卡片圆角、信息层级清晰，接近成熟阅读 App 的克制风格
- 视觉与阅读菜单重点参考 Legado with MD3：Material 3、共享元素封面过渡、折叠应用栏、预测性返回（具体借鉴清单见第 12 节）
- 浅色/深色/跟随系统，阅读主题独立于 App 主题
- Material You 动态取色（Android 12+，可选）
- 统一骨架屏、空态、错误重试、按钮 Loading、下拉刷新
- 动画只做页面切换、工具栏显隐、翻页/滚动过渡、下载进度
- 阅读器深浅色切换无闪烁

### 导航结构
- 底部导航：首页 / 书架 / 发现（分类排行）/ 我的
- 搜索、详情、目录、阅读器、下载管理、历史、设置作为独立页面
- 阅读器全屏，不留底部导航
- 返回栈保留列表滚动位置和筛选状态

### 阅读器共用基底与差异层

阅读器只做一个 Android 模块 `feature/reader`，内部拆 `core`、`comic`、`novel` 三个包，不拆成两个平级模块，减少构建与接线成本。

共用基底 `reader/core` 负责：
- 阅读器壳：全屏、工具栏显隐、锁定、亮度、屏幕常亮、方向锁定
- 输入：单击区、双击、音量键、返回手势、工具栏自动隐藏
- 状态机：加载/成功/失败/重试/章节切换/预取状态
- 章节导航：上一章/下一章、目录抽屉、章节结束页
- 进度与记录：断点恢复、已读标记、书签/历史入口、进度条
- 设置面板容器：主题、亮度、通用显示项及前后端设置同步
- 通用异常态：空章、失败重试、离线提示、缓存状态
- 与 Rust 的 `ReaderSession` 交互：打开章节、取内容、预取、销毁

漫画包 `reader/comic` 负责：
- 图片列表渲染、纵向/横向/双页布局、缩放平移、图片解码与占位、预取邻页、清晰度/适配模式、漫画专属设置

小说包 `reader/novel` 负责：
- 文本测量与分页、纵向滚动渲染、字体/行距/段距/边距/主题、文本选择/高亮/笔记、书内搜索、自动翻页、TTS

边界规则：
- 共用的是壳、状态、手势路由、导航、进度、设置框架，不强行统一“内容渲染器”。
- 内容区按 `ReaderContent` 插槽注入两份独立实现，避免漫画 Canvas 与小说分页互相牵制。
- 进度单位区分：漫画用页索引/滚动位置，小说用字符偏移/页索引；数据结构统一，语义各自实现。
- Rust 侧 `comic`、`novel` 抓取解析仍独立；共享 `protocol/codec/store/cache/download/ffi`，不为合并模块强行合并业务管线。

### 性能指标
- 冷启动 < 2 秒
- 缓存命中章节首屏 < 1.5 秒
- 阅读页滚动/翻页稳定 60fps
- 长图按宽度降采样，内存峰值可控，不 OOM
- 退出阅读器立即释放图片内存
- 预加载可取消、可限流
- 基线安装包 < 30MB，常驻内存 < 200MB（目标值）
- Baseline Profile + Macrobenchmark：Compose 自带默认 profile，再用 Macrobenchmark 生成覆盖启动与阅读路径的 profile 打进 release，实测为准

### 无障碍与适配
- 字体缩放跟随系统（阅读器内字号可在系统基础上再调）
- 所有图标按钮有语义标签
- 触摸目标不小于 48dp
- 适配横屏、平板、折叠屏宽度，阅读器行宽有最大限制

## 6. 数据模型（SQLite）

- `bookshelf(id, kind, source_id, book_id, title, cover, author, tags, group_id, pinned, last_chapter, updated_at)`
- `book_group(id, name, sort_order)`
- `progress(kind, source_id, book_id, chapter_id, page, char_offset, percent, updated_at)`
- `history(id, kind, source_id, book_id, chapter_id, title, cover, read_at)`
- `bookmark(id, kind, source_id, book_id, chapter_id, page, char_offset, note, created_at)`
- `highlight(id, kind, source_id, book_id, chapter_id, start_offset, end_offset, text, note, color, created_at)`
- `chapter_cache(kind, source_id, book_id, chapter_id, status, content_path, words, updated_at)`
- `download_task(id, kind, source_id, book_id, chapter_id, status, progress, total, error, created_at, updated_at)`
- `download_item(task_id, item_index, status, bytes, path, updated_at)` —— 漫画按页、小说按章节块记录，支持断点续传
- `reading_session(id, kind, source_id, book_id, chapter_id, started_at, duration_ms, pages, chars)`
- `cache_index(path, size, hash, last_access, kind)`
- `search_history(keyword, created_at)`
- `settings(key, value)`
- `source_state(strategy_id, version, last_error, updated_at)`

- 数据库迁移版本化；备份导出这些表 + 设置 + 书架，恢复时校验版本。

## 7. 目录结构

```
hhlz-core/
  Cargo.toml
  src/
    lib.rs
    model.rs
    codec.rs
    protocol.rs
    source/
      mod.rs
      comic.rs
      novel.rs
    library.rs
    storage/
      mod.rs
      db.rs
      cache.rs
    transfer.rs
    backup.rs
    importer/
      mod.rs
      epub.rs
      comic_archive.rs
    ffi.rs
android-app/
  app/
    src/main/java/.../
      shell/
      feature/
        discover/
        search/
        detail/
        library/
        download/
        settings/
        reader/
          core/
          comic/
          novel/
      theme/
      components/
```

## 8. 工程规范（轻量）

- `cargo fmt`、`cargo test` 必过；clippy 顺手清理明显问题，不追求零警告
- 协议/解码/URL 模板/正文提取必须有固定向量测试
- 每个策略模块独立、接口小、无循环依赖
- 每次提交只做一件事，写清楚改了什么/为什么
- 协议版本、数据库 schema 版本、策略版本分别记录
- 日志默认不打印 token 与完整正文；调试日志默认关
- token 存 App 私有存储即可（DataStore/文件），不做 Keystore、编码备份等额外防护；备份时可选择不带 token
- README + CHANGELOG + 策略替换说明
- 依赖少而稳：优先标准库和官方方案，不引大而全框架
- 不写通用插件 SDK、不搭服务端、不搞多余 CI 平台
- 单 crate/单 Gradle 模块下用包可见性维持边界，不允许包之间随意互相调用
- 只有出现真实编译或维护痛点时才拆分模块

### 8.1 数据规范

- ID 全部用强类型 newtype：`SourceId`、`BookId`、`ChapterId`、`PageIndex`、`CharOffset`，内部不用裸 `String/i32` 混传。
- 统一 `BookKind` 枚举；时间统一 UTC 毫秒；字段名带单位（`timeout_ms`、`size_bytes`、`progress_percent`）；百分比内部范围固定 0~100。
- 跨 FFI / 数据库 / 备份的 DTO 全部可序列化并带 `schema_version`；只读、不可变。
- 外部数据在边界校验：缺失字段给默认值或明确报错；未知枚举值降级为 `Unknown(raw)`，不让整条解析崩掉。
- 列表统一游标分页：`Page<T> { items, next_cursor, has_more }`，不用裸 offset 翻动态列表。
- 统一错误：`AppError { code, user_message, retryable, cause }`；外部输入解析不允许 `unwrap()`/`expect()`，错误在边界转换一次。
- 文本正文只规范换行，不擅自改内容；显示层负责控制字符清理。

### 8.2 SQLite 与文件存储

- WAL 模式、`foreign_keys=ON`、`busy_timeout=5s`；参数化查询，禁止字符串拼 SQL。
- 批量写入用事务；启动时一次性执行迁移；schema 版本必须记录。
- 内容文件与索引分离：大正文/图片放文件，数据库只存元数据、路径、大小、哈希。
- 缓存按 hash/内容 ID 命名，写入走“临时文件 → fsync → rename”原子流程。
- 常用索引：进度 `(kind, source_id, book_id)`、历史 `updated_at`、章节缓存 `(kind, source_id, book_id, chapter_id)`、缓存 LRU `last_access`、下载 `status`。
- 避免 N+1 查询；列表页只查元数据，详情内容按需加载；大批量删除分页提交。

### 8.3 接口规范

- 全局复用同一个 HTTP 客户端：连接池、keep-alive、统一超时（连接/读取/总时长）、统一 User-Agent。
- 网络诊断：IPv4 优先解析并自动回退（本机曾遇 IPv6 不可达）；域名/节点测速；代理与 DoH 作为可选高级项，默认关闭。
- 仅对可重试的网络错误/幂等请求做指数退避重试（最多 3 次、带抖动）；4xx、解析失败、解码失败不重试。
- 所有请求支持取消；同一资源并发请求做 single-flight 去重，多个页面共用同一个结果。
- 协议层只返回强类型模型，不允许把原始 JSON 直接交给 UI。
- 域名获取结果缓存；失败时按顺序切换备用域名并记录最近错误。
- FFI 只暴露一个 `AppCore` 门面 + DTO + typed error；不暴露 Rust 内部类型。
- FFI 异步调用 + 取消令牌；进度回调节流到 100~200ms 一次，不能每帧跨 FFI；FFI 调用不持有全局锁。
- Rust trait 单一职责、命名 `verb_noun`；避免布尔参数，能用枚举就用枚举；统一返回 `Result<T, AppError>`。
- Compose 统一单向数据流：`UiState`（不可变 data class）+ `Event`（sealed interface）；Composable 不写业务逻辑，不直接调网络。

### 8.4 内部调用统一

- 调用链固定：UI → ViewModel → `AppCore` FFI → Rust 服务 → 存储/网络；不允许第二条相同能力的调用路径。
- 漫画/小说共享 `library`、`storage`、`transfer` 的统一入口，按 `kind` 分发到各自 adapter，不各写一套查询和缓存。
- 解析、解码、哈希只做一次：下载流式写盘时顺便算 hash；缓存命中直接返回，不重复请求或重复解码。
- 大对象跨层传 `Arc`/只读引用，避免克隆整章正文、整份 JSON、整个图片数组。
- CPU 密集（AES、zlib、图片头解析、正文处理）用 `spawn_blocking`，不阻塞异步运行时。
- 网络/下载任务用有界队列，统一优先级：当前页 > 预取 > 下载 > 后台刷新。
- 结果缓存做失效策略：token 变化、源切换、备份恢复后统一清空对应内存缓存。
- 日志用结构化字段 + span 计时，热路径日志先判断级别再格式化。

### 8.5 代码级小优化

- Rust 侧：预分配容量、复用缓冲区、热路径少用 `format!`、避免不必要的 `clone/collect`；释放构建开启 LTO、strip 符号，优化等级以实测为准。
- Compose：Kotlin 2.0.20+ 默认 strong skipping，不要机械给类/集合加 `@Immutable`/`@Stable`（会强制结构相等，复杂集合可能反而更慢）；优先真正不可变的数据模型与稳定参数。`LazyColumn/LazyRow` 用稳定 key + `contentType`；列表项组件稳定避免多余重组。
- 缩放/拖动放 `graphicsLayer`/绘制阶段，不因每帧手势触发重组。
- 图片按目标尺寸降采样解码；阅读器离屏后立即释放 Bitmap 内存。
- 列表滚动/搜索输入做防抖；不绑定在所有状态上的大对象避免无谓重组。
- 数据库打开、迁移、网络预热放后台线程；冷启动只做首屏必需工作，其余延迟初始化。
- 下载先写临时文件再 rename；支持 Range 的源尽量断点续传。
- 内存缓存只放热元数据，不把整章正文和整本图片常驻内存。
- 优化前先量测；没有可测收益或明显增加复杂度的“花活”不做。

### 8.6 检查方式

- 外部网络/文件输入解析不要直接 `unwrap/expect`；内部初始化与测试可正常用。
- 代码自查：基本边界校验、错误提示、取消支持、不重复请求、索引、主线程 IO、每帧重组、内存峰值。
- 对编码/解码、章节首屏、数据库批量写、预取耗时保留简单基准，改动后回归。
- 所有规则从 P1 开始执行，不等最后统一返工。

### 8.7 Android 平台适配（按本机实际，够用即可）

- 目标设备：当前手机 Android 17 / API 37、arm64-v8a、系统页大小 4096 字节；`minSdk=26`，`compileSdk/targetSdk` 用 AndroidX/Compose 稳定版支持的最高版本。
- ABI：release 只打包 `arm64-v8a`（自用省包体）；需要模拟器时另出 debug 变体。
- Native 库按 16KB 页对齐构建（NDK r28+/`cargo-ndk`），构建后跑一次 `zipalign -c -P 16 4 app-release.apk` 确认即可；不强制准备 16KB 模拟器。
- 只声明系统运行必须的权限：`INTERNET`、`ACCESS_NETWORK_STATE`、`POST_NOTIFICATIONS`、`FOREGROUND_SERVICE`、`FOREGROUND_SERVICE_DATA_SYNC`；不申请存储权限，导入/导出用 SAF。
- 下载使用前台服务（`dataSync`）显示进度，完成后停止；需要重试时用 WorkManager，不做后台轮询。
- 数据放 App 私有目录；备份与恢复用 App 内本地导出/恢复，不接系统云备份，不做备份编码；不设 `FLAG_SECURE` 等截屏保护。
- 签名文件自己留一份，versionCode 递增；关闭 debuggable 即可，不额外做加固。
- 主题：Material 3 + 动态取色（Android 12+，可选），阅读主题独立。

### 8.8 测试与日志（轻量）

- Rust 单元测试 + 固定测试向量（编码/解码、URL 模板、正文提取）；协议用本地 mock HTTP 覆盖签名、解码、超时、常见错误；解析器用真实样本回归。
- 真机手动冒烟为主：安装、搜索、打开详情、连续阅读、翻页/滚动、离线、下载、备份恢复；不做大型测试矩阵和逐个权限组合测试。
- 性能：用 Macrobenchmark 或真机日志看冷启动与滚动/翻页耗时；Baseline Profile 作为收尾可选优化，不拖进度。
- 崩溃与日志：Rust/Kotlin 简单异常捕获，日志轮转（≤2MB×3）、默认不打印 token 与完整正文。
- 基本检查：`cargo fmt --check && cargo test`；`./gradlew testDebugUnitTest assembleRelease`；装到当前手机按验收清单跑一遍。

## 9. 里程碑

### P0 契约与骨架（0.5 周）
- P0.0 先完成本机环境自检、工具链可用性验证与项目骨架（见 13.1）
- 固定 DTO、错误码、策略接口、测试样本目录
- `ContentSource`、`ContentDecoder`、`SourceRegistry`、`DecoderRegistry`、`LibraryStore`、`ContentWriter` 接口骨架与空实现
- 单个 Rust crate + UniFFI 最小调用
- 验收：Kotlin 调 Rust 成功返回数据

### P1 核心能力（1.5 周）
- 签名、AES-CBC/ECB、图片解码、Base64/zlib、协议请求
- SQLite、磁盘缓存、设置、策略注册/降级
- 验收：固定测试向量逐字节通过；断网读缓存

### P2 内容管线（1.5 周）
- 漫画：目录/章节、占位识别、URL 模板、尺寸探测、并发预取
- 小说：预览识别、完整正文、分章缓存、降级
- 验收：3 种不同命名规则章节 + 指定小说正文哈希一致

### P3 App 壳与基础页（1 周）
- Compose 主题/导航/组件；首页、搜索、详情、目录、书架占位
- 验收：真机可搜索、打开详情、进目录

### P4 阅读器共用基底 + 漫画渲染（2 周）
- 先搭共用基底：壳、工具栏、手势路由、状态机、章节导航、进度、设置面板框架
- 漫画渲染：纵向/横向/双页、跨章无缝连读、缩放、手势、亮度、锁定、预取、章节切换、书签、进度
- 验收：基底两路复用；连续读 30 话无崩溃，缩放手势顺滑，缓存命中首屏达标

### P5 小说渲染（1 周）
- 在共用基底上接小说分页/滚动、跨章连续、全部排版设置、简繁转换、章节插图、主题、手势、书内搜索、书签、标注、自动翻页、系统 TTS
- 验收：复用同一基底；连续读 50 章无崩溃，进度/标注可恢复

### P6 书架/历史/下载/离线（1 周）
- 分组、排序、批量管理、下载队列与通知、离线阅读、导出、阅读统计与热力图
- 验收：断网可读已下载内容；杀进程后下载任务和进度正常

### P7 设置/备份/本地导入/打磨（1 周）
- 域名与策略状态、备份恢复、本地 TXT/EPUB/CBZ 导入
- 深色模式、无障碍、横屏/平板适配、空态/异常态
- 验收：备份恢复后书架/进度/书签一致；本地书可阅读

### P8 收尾（0.5 周）
- 性能优化、日志清理、文档、策略替换演练
- 16KB 对齐检查、SAF 导入导出、真机冒烟
- 按第 8 节逐项检查数据规范、接口规范、内部调用与代码级小优化
- 验收：模拟换 key 只改 Rust 策略+测试即可恢复；功能清单、规范清单逐项通过

## 10. 风险与应对

| 风险 | 应对 |
|---|---|
| 接口/签名变化 | 协议层集中；保留样本；清晰错误提示 |
| 解码 key/iv 变化 | Codec 参数化 + 策略配置 |
| 漫画 URL 规则变化 | Resolver 多策略，失败保留占位不影响其它章 |
| 小说内容规则变化 | NovelTextResolver 独立，可降级/本地导入 |
| 后续新增内容源 | 统一 `ContentSource` + `SourceRegistry`，`BookRef` 带 source_id，UI/存储不改 |
| 后续新增解码方式 | 统一 `ContentDecoder` + `DecoderRegistry`，配置引用 decoder_id，补测试向量 |
| 大图 OOM | 降采样、分段解码、磁盘缓存上限 |
| 小说长章卡顿 | 分段渲染、懒布局、缓存分页 |
| token 过期 | 状态检测 + 引导重新导入 |
| 下载进程被杀 | 前台服务 + 持久化任务状态 + 断点续传 |

## 11. 最终验收

- 以上「整个 App 的功能」「漫画阅读器」「小说阅读器」清单逐项可用
- 不包含非目标功能（社区/社交/会员/广告/视频/云服务）
- 包体小、启动快、阅读流畅、离线可用
- 新解码/新接口策略替换不需要改 UI 与数据层
- 新增一个源只需实现 `ContentSource` 并注册；新增一种解码只需实现 `ContentDecoder` 并注册，均不改 UI/存储
- 在当前手机（Android 17 / API 37 / arm64-v8a / 4KB 页）安装运行正常；`zipalign -c -P 16 4` 通过
- 第 8 节的数据规范、接口规范、内部调用、代码级优化与检查清单全部通过

## 12. 参考实现与借鉴清单（Legado 及分支）

只借鉴交互、信息结构与视觉模式，不复制代码；不引入其书源规则引擎、JS/Rhino、Web 发现、RSS、多用户/云同步等重量级部分。

### 主参考
- 原版 Legado（gedoor/legado）：阅读器功能边界、设置项分类、阅读状态机与书源能力抽象。
- Legado with MD3（HapeLee/legado-with-MD3，含活跃分支）：优先参考 UI 与阅读菜单（Material 3、迁移 Jetpack Compose、预测性返回、共享元素动画、折叠应用栏、平板布局）。
- 其他分支（阅读Max/阅读Sigma/mcmy 的 MD3 分支等）只挑阅读记录、主题、排版、无障碍、高亮/书签交互，不整套照搬。

### 小说阅读器借鉴（必做）
- 阅读菜单：单击中部显隐，顶部/底部主菜单 + 二级面板，底部设置分主题/排版/其他；统一 Bottom Sheet，切换动画一致，亮暗切换不闪。
- 排版：字体（系统/自定义 TTF）、字号、字重、字距、行距、段距、首行缩进、对齐、左右边距、页眉页脚（章节名/时间/电量/页码）、最大行宽、简繁转换、本地替换净化规则。
- 主题：纸白/护眼/羊皮/夜间/纯黑/自定义背景与文字色，明暗两套阅读配色与跟随系统，自定义背景图或纯色。
- 翻页：覆盖/仿真/滑动/滚动/无动画；点击左右区、音量键、手势；自动翻页/定时滚动（可调速）。
- 阅读辅助：目录抽屉与章节定位、书内搜索/全文搜索、书签、文本选择菜单（多行/图标/自定义排序）、划线高亮与笔记、章节内插图与点击放大、脚注/链接跳转、系统 TTS（朗读高亮、章末自动下一章）。
- 进度与状态：页码/百分比/剩余时间、章节内进度记忆、退出恢复、下一章预取、翻页动画中途打断正确落位。
- 重排与恢复：横屏双页（可选）、小窗/分屏、字号变化后保持阅读位置、后台恢复不跳页。

### 漫画阅读器借鉴（必做）
- 与小说共用阅读器壳、菜单、手势路由、进度与设置面板；漫画专属调整项单独分组。
- 条漫纵向连续滚动与跨章无缝、点击/音量键/滑动/方向键翻页、日漫右到左、双页（横屏/平板可选）。
- 缩放：双击放大还原、双指缩放、拖动平移、适应宽度/高度/原始尺寸；缩放中心跟随双指中点。
- 图片加载：占位/进度/失败重试/邻页预取（N+3，可取消/限流）、内存回收、白缝修正与边缘留白处理。
- 长图：按宽度降采样、分段解码、缩放后细节清晰，快速滑动不卡顿不 OOM。
- 章节/书签：滑到章末自动接下一章、回拉上一章、章节边界提示、按页或滚动位置书签与进度、目录高亮当前章。
- 清晰度/画质：按源支持切换，失败回退。

### 书架/首页/记录借鉴（选做）
- 书架：网格/列表/紧凑布局、分组与智能分组（已读/未读/更新）、置顶/排序、批量管理、封面圆角与进度条、长按菜单。
- 详情：共享元素封面过渡、折叠应用栏、紧凑标签、开始/继续阅读主按钮、目录/最新章节/下载入口。
- 首页：位置明确的搜索入口、分类/排行卡片、继续阅读横条、下拉刷新与骨架屏。
- 阅读记录与统计：时间轴、章节维度、周/月/年汇总、连续天数、热力图（默认只保留简洁的一种视图）。
- 设置与关于：分类清晰，危险操作二次确认，导出/备份/恢复入口集中。

### 借鉴但明确不做（避免变重）
- 书源规则编辑器、JS/Rhino 执行、Web 发现/网页书源、RSS、订阅源调试、TTS 源调试、多用户/社区/评论/云同步、复杂主题包市场、插件系统、手柄/墨水屏/TV 专用模式、PDF/7Z/CB7、OCR、AI 翻译改写。
- 不照搬 Legado 的 View 体系、数据库结构和全部设置项；只吸收对单人阅读有实际收益的项。

## 13. AI 开发协作与交接规范（适配本机环境）

### 13.1 本机特殊环境（每次开工先核对）
- 开发机就是用户手机：Android 17 / API 37、arm64-v8a（aarch64）、4KB 页；Ubuntu 24.04 运行在 proot 里（DSH Go），不是 x86_64 PC，没有 KVM/模拟器。
- **不能运行 x86_64 二进制**：Google 官方 NDK 的 clang/ld 等 `linux-x86_64` 工具不能直接跑；Rust 只编译 host `aarch64-unknown-linux-gnu` 与目标 `aarch64-linux-android`，Android `.so` 用 rust-lld + NDK sysroot 库链接。
- Rust：rustup 装在 `$HOME/.cargo`；本机 host 工具链 aarch64-unknown-linux-gnu；补 target `aarch64-linux-android`。
- Android：JDK 21（`/usr/bin/java`）、Gradle 9.9.4、AGP 9.5.3、Kotlin 2.5.0、Compose BOM 2026.12.00；SDK platform `android-37.0`、build-tools 37；`android.aapt2FromMavenOverride` 必须指向本机可执行的 aapt2（Debian/Android build-tools 的 aarch64 版），否则 AGP 会下载 x86_64 aapt2 跑不起来。
- NDK：`ANDROID_NDK_HOME` 指向解压的 NDK r28c，但只使用其 `sysroot` 头文件/库与 `libunwind.a` 等对象文件，不执行其 x86_64 工具链。
- 没有模拟器；验收 = 本机 Gradle 构建成功 + APK 安装到当前手机手动冒烟，产出 APK 放 `/sdcard/Download/DSH-Go/`（新 App 产出建议放 `/sdcard/Download/DSH-Go/hhlz-reader/`），每次给用户明确的文件名、大小、sha256、装前卸载/覆盖说明。
- 环境自检脚本：`scripts/check-env.sh`（核对 java/cargo/rustc/target/gradle/SDK/NDK/aapt2），构建脚本：`scripts/build-rust.sh`、`scripts/gen-bindings.sh`、`scripts/build-apk.sh`、`scripts/test.sh`。

### 13.2 仓库文档（AI 交接的“记忆”）
代码仓库根目录固定维护以下文档，任何 AI 接手先读这五份，再读 HANDOFF：
- `AGENTS.md`：硬规则（架构边界、禁止项、构建命令、提交与交付约定）。
- `HANDOFF.md`：**当前状态**（唯一实时进度源）。每次会话结束前必须更新。
- `docs/TASKS.md`：P0–P8 任务清单（ID、状态、验收、依赖）。
- `docs/DECISIONS.md`：架构/选型决策记录（背景、选项、决定、后果），只追加。
- `docs/ENVIRONMENT.md`：本机工具链路径、版本、已踩坑与解决命令（可复制）。
- `docs/TESTING.md`：测试命令、固定样本与期望哈希、真机冒烟清单。
- `CHANGELOG.md`：面向用户的变化记录（每个里程碑/版本一条）。

### 13.3 HANDOFF.md 模板（每次更新）
```
# HANDOFF
更新时间：YYYY-MM-DD HH:MM
当前里程碑/任务：P0 / <任务ID>
状态：进行中 / 完成 / 阻塞

## 已完成（可验证）
- <改动点>：<文件路径>、<验证命令与结果>

## 环境与产物
- 工具链版本、关键路径、构建命令
- APK 路径、大小、sha256、测试设备/结果
- 测试样本/日志路径

## 已知问题与限制
- <现象、复现步骤、相关日志行、已尝试方案>

## 下一步（只写一个最具体的动作）
- <动作>：<文件/命令/验收>

## 待用户回答/操作
- <需要用户在手机上做什么>
```

### 13.4 每个任务的工作流（小步闭环）
1. 读 `AGENTS.md` → `HANDOFF.md` → `docs/TASKS.md`，确认环境（`scripts/check-env.sh`）。
2. 选一个可独立验收的小任务（一个垂直切片），先写/改接口与测试向量，再实现。
3. 改完运行：`scripts/test.sh`（cargo fmt/check/test）、`scripts/build-rust.sh`、`scripts/build-apk.sh`（或对应命令）；记录实际输出，不编造。
4. 真机验证需要用户操作时，给出清晰文件名+sha256+操作步骤；用户反馈后写入 HANDOFF（含截图/日志）。
5. 收尾更新 `HANDOFF.md`、`docs/TASKS.md`、必要时 `docs/DECISIONS.md`/`docs/ENVIRONMENT.md`/`CHANGELOG.md`；最终回复给“结论 + 产物路径 + 下一步”。
6. 未完成/阻塞也写 HANDOFF：阻塞条件、复现、已尝试方案，恢复时直接从 HANDOFF 继续。

### 13.5 AI 开发约束（避免上下文丢失与返工）
- 不依赖聊天记录作为唯一依据：所有重要结论、路径、版本、哈希、报错原文必须落到仓库文档。
- 文档里只写可执行的事实：命令带路径，引用符号带文件名与行号/函数名，避免“大致/可能”。
- 一次只开一个活动任务；不要顺手重构无关模块。改动跨文件用 patch，改完自测。
- 不把密钥/完整正文/账号 token 写进文档、日志或测试输出；样本只保留测试用的编码/脱密小片段与哈希。
- 不猜版本：装包/依赖版本、SDK/AGP 版本以 `docs/ENVIRONMENT.md` 或命令输出为准。
- 大文件、构建产物、缓存不进仓库；构建产物统一放 `/sdcard/Download/DSH-Go/hhlz-reader/`。
- 每个里程碑结束必须：验收逐项过、HANDOFF 写出可复现步骤、更新 TASKS 状态、生成安装包（sha256 记录）。
- 用户要求“继续/开工”时：从 HANDOFF 的“下一步”直接接着做，不重新问已确认过的偏好。
