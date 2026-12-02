# AsoulOpt 配置迁移到 AppOpt

AsoulOpt（`Magisk_AsoulOpt`，作者 nakixii）的配置在 `/data/adb/naki/asopt.conf`，
只有三样东西：一个全局 `mode`、一个全局 `rt`，以及若干行「包名 mode rt」。
AppOpt 的配置是「指令行 + 规则块」，所以要过一层转换。

`tools/asopt2appopt.py` 做这件事。

---

## 一、AsoulOpt 的配置长什么样

```
mode=0
rt=0
com.miHoYo.Yuanshen 0 0
com.tencent.tmgp.sgame 1 0
```

| 字段 | 取值 | 含义 |
|---|---|---|
| `mode` | 0 | 硬亲和：只 `sched_setaffinity` |
| | 1 | 软迁移：写 cpuset + `sched_pipeline_special` + fpsgo `boost_affinity` |
| | 2 | 硬迁移：额外写 fpsgo `fbt_attr_by_pid` |
| `rt` | 0 / 1 | 1 时对 1–2 个线程设 `SCHED_RR \| RESET_ON_FORK`，优先级 1 |

全局值写在文件开头，后面的「包名 mode rt」按包覆盖。

---

## 二、怎么用

```bash
# 1. 从手机取出配置
adb pull /data/adb/naki/asopt.conf

# 2. 转换
python3 tools/asopt2appopt.py asopt.conf -o applist.conf

# 只看解析结果，不生成
python3 tools/asopt2appopt.py asopt.conf --list-only

# 不读 asopt.conf，导出 AsoulOpt 内置的全部 333 个游戏（逐组还原其线程规则）
python3 tools/asopt2appopt.py --full -o applist.conf
```

生成的 `applist.conf` 直接替换模块里的 `/data/adb/modules/appopt/applist.conf`
即可；AppOpt 有 inotify，保存后自动重载。

---

## 三、语义映射

### 3.1 mode

| AsoulOpt | AppOpt | 等价程度 |
|---|---|---|
| `mode=0` 硬亲和 | 线程规则绑固定簇 + `@sched=off` | **等价**：都是「定死在哪几个核」 |
| `mode=1` 软迁移 | 工作线程规则放宽到 `e-core,p-core` + `@sched=on` | **近似** |
| `mode=2` 硬迁移 | 同上 | **近似** |

`mode=1/2` 在 AsoulOpt 里是通过 cpuset + WALT `sched_pipeline_special` + fpsgo
`boost_affinity` 告诉厂商调度器「我要在这组核上，请配合」。AppOpt 没有这条通道，
最接近的是 `@sched=on`：在规则允许的集合内按簇负载换。两者目的一致（让线程待在
合适的核上），实现路径不同。

> `@sched` 是**全局**开关，不能像 `mode` 那样逐游戏设置。转换脚本的处理是：
> 只要有一个游戏是 `mode=1/2` 就整体 `@sched=on`，并在文件头列出那些原本 `mode=0`
> 的应用，提示它们也会进入动态调度判定（只影响 Worker / Background 角色的线程，
> 主线程与渲染线程不受影响）。

### 3.2 rt

| AsoulOpt | AppOpt |
|---|---|
| `rt=0` | `@rt=off` |
| `rt=1` | `@rt=per_app` + `@rt.app=<包> on auto 2` |

两边用的都是 `SCHED_RR \| SCHED_RESET_ON_FORK`、优先级 1，且都只动自己提升的线程。
上限取 2，对应 AsoulOpt 金字塔里「1 个上超大核 + 1 个上中核」。

### 3.3 线程分配

AsoulOpt 是固定金字塔：**1 个线程进 hp、1 个进 p、其余命中的全进 e**，具体挑谁由
`/proc/<tid>/schedstat` 的累计运行时间决定（选最闲的）。AppOpt 没有负载挑选，
只能按线程名静态分档：

| 档位 | 线程名 |
|---|---|
| `hp-core` | MainThread、UnityMain、GameThread、`_DummyMain`、`__DummyMain`、`__DoubleMain`、MiniRainbowMain、WZM_Main、Mainloop、MINECRAFT MAIN、DAVA Engine Mai* |
| `p-core,hp-core` | RenderThread、GLThread、UnityGfx*、RHIThread、VkThread、SDLThread、GPU Submission、SCERender、SHPD Render、MiniRenderThrea*、Render T*、Draw Thread、DAVA::RhiThread、Rendering Pool、RBX Worker |
| `e-core`（mode 0）<br>`e-core,p-core`（mode 1/2） | Thread-*、FunctionMarshal、TfLite、Update Thread |

带 `*` 的是因为原字符串是被内核 `comm` 截断到 15 字节的形态
（`DAVA::RhiThread` 正好 15 字节，`MiniRenderThrea` 是 `MiniRenderThread` 的截断）。

**不写包级规则**是关键：AppOpt 对「有线级规则但本线程未命中、且没有包级规则」的线程
保持原亲和性（`@unmatched=keep`），这与 AsoulOpt「未命中名表的线程完全不动」一致。
如果写了包级规则，未命中线程会被拉到包级集合，反而比 AsoulOpt 更激进。

---

## 四、做不到等价的地方

| 项 | 说明 |
|---|---|
| 挑最闲线程上大核 | AppOpt 没有 `schedstat` 横向比较，只能按名字静态分档。多线程渲染的游戏里，AsoulOpt 可能挑到 `Thread-7` 进 hp，AppOpt 会把它和其余 `Thread-*` 一起放 e |
| 厂商调度器联动 | WALT `sched_pipeline_special`、fpsgo `boost_affinity` / `fbt_attr_by_pid` 都没有对应实现。MTK 机型上只改亲和性，厂商 boost 逻辑仍可能按自己的判断改回去 |
| 逐游戏 `@sched` | 全局开关，混合 mode 时只能整体取一个值 |
| 机型指纹表 | AsoulOpt 内置 SoC 指纹 → 三簇掩码；AppOpt 用 `cpu_capacity` 推断。两者在各自支持的机型上结果可能不同 |

反过来，AppOpt 做到而 AsoulOpt 没做的：未知 SoC 上有明确的「不适用」日志、
`cpusetsize` 按实际核数给（不是写死 4 字节）、`sched_setaffinity` 失败会区分
EPERM / ESRCH 而不是静默忽略。

---

## 五、与现有 applist.conf 合并

`tools/asopt2appopt.py --full` 生成的是纯游戏配置。如果还想保留原有的日常应用规则
（微信、QQ、抖音等），按下面三步拼：

1. **指令行只能有一份**。取并集，冲突时以你需要的为准：
   ```
   @unmatched=keep
   @sched=off          # 或 on，看你是否需要动态调度
   @rt=per_app
   @rt.app=com.x on auto 2
   ```
2. **包不重复**。同一个包在两个文件里都有规则块，AppOpt 会把两份都加载进来；
   包级规则是**后写的覆盖前面的**，只有最后一条生效，通常不是你想要的，删掉其中一个。
3. **规则块直接拼接**即可。线程规则按包索引、同档取并集，顺序无关；但**包级规则
   （`包名=核集合`）的先后决定谁生效**——后写的赢，所以拼接时把想保留的那份放后面。

---

## 六、验证

转换后的配置可以直接用 AppOpt 加载，看启动日志：

```
配置文件解析完成，共加载 926 条规则
未匹配线程: keep（保持原有亲和性）
S7 动态分配: off（不采样，行为与静态规则一致）
RT 调度: per_app（2 个应用启用），每应用上限 2，RR 时间片 3 ms
```

`333 个游戏`按 29 个分组各写 1–4 条线程规则，合计 926 条，解析在启动时一次完成，之后靠 mtime 判断
是否需要重载，运行期不重复解析。

真机上还需要确认：`hp-core` / `p-core` / `e-core` 是否被正确识别（看
`CPU 拓扑: ... 依据=capacity`），以及目标线程是否真的落在预期核上
（`adb shell taskset -p <tid>`）。

## 七、随模块附带的现成配置

`module/applist.asoulopt.conf` 是本工具 `--full` 的产物（333 个应用、926 条线程
规则），随模块一起安装到 `/data/adb/modules/AppOpt/applist.asoulopt.conf`。

**它不会自动生效**，避免升级模块时覆盖你自己写的规则。要启用二选一：

1. Web 设置页 →「规则配置文件」改为 `/data/adb/modules/AppOpt/applist.asoulopt.conf`
   （即时切换，原文件保留）；
2. `cp /data/adb/modules/AppOpt/applist.asoulopt.conf /data/adb/modules/AppOpt/applist.conf`。

二者都是全量替换，不与你现有规则合并。想合并请按第五节用脚本生成后手工拼接。

## 八、RT 与 AsoulOpt 的对应关系

AsoulOpt 的 `rt=1` 是「给这个包的渲染线程套 SCHED_RR」。AppOpt 把它拆成两步：

- **范围**：设置页「RT 实时调度」选「按规则开启」（写 `@rt=per_app`）；
- **应用**：规则页每个应用右侧的 `RT` 按钮，点一下写 `@rt.app=<包名> on auto`。

参数固定为 AsoulOpt 的缺省值：自动挑选 Critical 线程、每应用最多 2 个、RR 时间片
3 ms。设置页不再暴露上限与时间片输入，需要改时直接编辑配置文件里的
`@rt.max` / `@rt.timeslice`。全部应用的 RT 都关掉后 `@rt` 自动回到 `off`，
内核时间片随之还原。

注意 RT 的生效前提：该应用的允许核心不超过 2 个（`auto` 只认这种线程），
否则只登记不提升。

## 九、内置表的逆向核对

`tools/asoulopt_games.txt` 与 `tools/asoulopt_groups.json` 来自对 AsoulOpt 二进制
的逆向，不是猜的。核对对象与结论如下。

### 被核对的对象

```
文件    AsoulOpt（Module 里 /data/adb/naki/AsoulOpt 之外的 ldd 二进制）
版本    Kana / versionCode 284
大小    37208 字节，ELF64 aarch64 PIE，无 section header
sha256  2ac898071119f31ee9080df4eebe2df86dbb67c7e8c4a5b405cbad6000766cf8
```

### 数据结构

二进制把游戏表放在第二个 LOAD 段（文件偏移 `0x8150`，虚拟地址 `0xc150`）：

- **包名**：8 字节指针数组，指向 `.rodata` 里的 C 字符串；
- **线程规则**：紧邻的 `{ char *name; uint64_t count; }` 数组，`count` 取 1 或 2，
  个别取 0（含义是「不处理」）；
- 两者按「一组包名 + 该组规则」成组排列，整表共 **29 组**。

`FUN_0010546c` 逐组构造内部链表：先按组读包名数组（`lVar15 != 0x558` 这类
循环上限就是字节数），再读该组规则表或写入硬编码的单条规则。少数单包组不建
数组，直接 `plStack_10148[1] = (long)"com.xxx"`；`com.netease.wotb` 等 4 个包则
放在**栈上临时数组**里，只在文件里出现字符串、找不到指针引用——只看数据区会
误判为死字符串。

### 包名核对

| 来源 | 数量 |
|---|---|
| 数据区指针数组（11 个块） | 316 |
| 栈上临时数组 | 4 |
| 代码内联的字符串常量 | 13 |
| **合计（去重后）** | **333** |

反向验证：把二进制里所有形似包名的可打印字符串取出，得 337 个；减去 4 个非包名
（`libc.so`、`libdl.so`、`android.app.IActivityManager`、`android.app.IProcessObserver`）
正好 333，与上表一致。

### 规则核对

29 组共 926 条生效规则（`count=0` 的已剔除）。典型分组：

| 组 | 包数 | 规则 |
|---|---|---|
| 1 | 171 | TfLite 1、Thread- 1、UnityGfx 1、UnityMain 2 |
| 25 | 33 | Thread- 2、__DoubleMain 0 |
| 27 | 16 | GLThread 2 |
| 7 | 10 | RenderThread 1、GameThread 2、Thread- 2 |
| 9 | 11 | GameThread 1、RHIThread 2 |

`com.digitalextremes.warframemobile` 那组的第 2 条规则指向字符串
`/data/adb/naki/asopt.conf`（配置自身的路径），不可能是线程名，已按无效项丢弃，
该包只保留 `Thread-` 一条。

### 与 AsoulOpt 行为的关系

线程名集合与分组是**逐字节还原**的；分配策略不是。AsoulOpt 在候选线程里按
`schedstat` 挑最闲的放上大核，并受 `count` 限制数量；AppOpt 没有负载采样，
只能把「该组列出的名字」静态映射到固定簇。所以本配置是「处理哪些线程」等价、
「这些线程怎么分核」近似。

重新生成：

```
python3 tools/asopt2appopt.py --full -o module/applist.asoulopt.conf
```
