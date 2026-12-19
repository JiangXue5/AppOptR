#!/usr/bin/env python3
"""Generate docs/CONSTANTS.md from AppOpt sources (production consts only)."""
import os
import re

SRC = "/workspace/AppOpt/src"
OUT = "/workspace/docs/CONSTANTS.md"

DECL = re.compile(
    r'^[ \t]*(?P<vis>pub(?:\([^)]*\))?\s+)?(?P<kw>const|static)\s+(?P<mut>mut\s+)?'
    r'(?P<name>[A-Z_][A-Z0-9_]*)\s*:\s*(?P<ty>[^=]+?)\s*=',
    re.MULTILINE,
)
ABI_NAME = re.compile(
    r'^(PERF_|FLAG_|SCHED_|READ_FORMAT|INDEX_(INST|CYCLES|MISS)|EBPF_EVENT_|'
    r'CPU_SETSIZE|CPU_WORD_BITS|CPU_WORDS|APPLIED_CAPACITY)')


def mask(text):
    n = len(text)
    m = [True] * n
    i, state, hashes = 0, None, 0
    while i < n:
        c = text[i]
        if state == 'line':
            if c == '\n':
                state = None
            else:
                m[i] = False
            i += 1
            continue
        if state == 'block':
            if text.startswith('*/', i):
                m[i] = m[i + 1] = False
                i += 2
                state = None
                continue
            m[i] = False
            i += 1
            continue
        if state == 'str':
            if c == '\\':
                m[i] = False
                if i + 1 < n:
                    m[i + 1] = False
                i += 2
                continue
            if c == '"':
                m[i] = False
                i += 1
                state = None
                continue
            m[i] = False
            i += 1
            continue
        if state == 'raw':
            end = '"' + '#' * hashes
            if text.startswith(end, i):
                for k in range(i, i + len(end)):
                    m[k] = False
                i += len(end)
                state = None
                continue
            m[i] = False
            i += 1
            continue
        if state == 'char':
            if c == '\\':
                m[i] = False
                if i + 1 < n:
                    m[i + 1] = False
                i += 2
                continue
            if c == "'":
                m[i] = False
                i += 1
                state = None
                continue
            m[i] = False
            i += 1
            continue
        if text.startswith('//', i):
            state = 'line'
            m[i] = m[i + 1] = False
            i += 2
            continue
        if text.startswith('/*', i):
            state = 'block'
            m[i] = m[i + 1] = False
            i += 2
            continue
        r = re.match(r'r(#*)"', text[i:])
        if r:
            state, hashes = 'raw', len(r.group(1))
            for k in range(i, i + len(r.group(0))):
                m[k] = False
            i += len(r.group(0))
            continue
        if text.startswith('b"', i):
            state = 'str'
            m[i] = m[i + 1] = False
            i += 2
            continue
        if c == '"':
            state = 'str'
            m[i] = False
            i += 1
            continue
        if c == "'":
            r = re.match(r"'(\\.|[^\\'])'", text[i:])
            if r:
                for k in range(i, i + len(r.group(0))):
                    m[k] = False
                i += len(r.group(0))
                continue
            i += 1
            continue
        i += 1
    return m


def block_ranges(text, m, pattern):
    """Offsets of `{ ... }` bodies that follow each match of pattern."""
    out = []
    for mm in re.finditer(pattern, text):
        if not m[mm.start()]:
            continue
        j, depth = mm.end(), 0
        while j < len(text):
            if m[j]:
                if text[j] == '{':
                    depth += 1
                    break
                if text[j] == ';':
                    break
            j += 1
        if j >= len(text) or text[j] != '{':
            continue
        k, depth = j, 0
        while k < len(text):
            if m[k]:
                if text[k] == '{':
                    depth += 1
                elif text[k] == '}':
                    depth -= 1
                    if depth == 0:
                        break
            k += 1
        out.append((j, k))
    return out


def classify(name, ty, val):
    if name == '_':
        return 'OTHER', '编译期断言，不迁移'
    if ABI_NAME.match(name) or ty.startswith('libc::'):
        return 'ABI', '`sys/abi.rs`'
    if ty in ('Duration', 'std::time::Duration'):
        return 'TIME', '`consts::time`'
    if ty == '&str':
        inner = val.strip()
        if inner.startswith('"') and (inner[1:2] in ('/', '~') or inner.startswith('"./')):
            return 'PATH', '`consts::path`'
        if name.endswith(('_PATH', '_DIR', '_NAME', '_FILE')):
            return 'PATH', '`consts::path`'
        return 'OTHER', '保留原处（文案 / `include_str!`）'
    if ty in ('f64', 'i32'):
        return 'THR', '`consts::thr`'
    if ty in ('usize', 'u32', 'u64', 'u8', 'u16', 'i64'):
        if re.match(r'^(SKIP_|E$|P$|HP$)', name):
            return 'OTHER', '随枚举迁移（下标）'
        if name.endswith(('_SECS', '_MS', '_US')):
            return 'TIME', '`consts::time`（裸数字，需改 `Duration`）'
        return 'CAP', '`consts::cap`'
    return 'OTHER', '保留原处（表 / 结构体初值）'


def parse(path):
    text = open(path, encoding='utf-8').read()
    m = mask(text)
    starts = [0]
    for i, c in enumerate(text):
        if c == '\n':
            starts.append(i + 1)
    test_ranges = block_ranges(text, m, r'#\[cfg\(test\)\]')
    fn_ranges = block_ranges(text, m, r'\bfn\s+[A-Za-z_][A-Za-z0-9_]*')

    def line_of(off):
        lo, hi = 0, len(starts) - 1
        while lo < hi:
            mid = (lo + hi + 1) // 2
            if starts[mid] <= off:
                lo = mid
            else:
                hi = mid - 1
        return lo + 1

    items = []
    for mm in DECL.finditer(text):
        if not m[mm.start()]:
            continue
        off = mm.start()
        if any(a <= off <= b for a, b in test_ranges):
            continue
        j = mm.end()
        depth, k = 0, j
        while k < len(text):
            if m[k]:
                c = text[k]
                if c in '([{':
                    depth += 1
                elif c in ')]}':
                    depth -= 1
                elif c == ';' and depth == 0:
                    break
            k += 1
        val = ' '.join(text[j:k].split())
        items.append({
            'name': mm.group('name'),
            'kw': mm.group('kw'),
            'ty': ' '.join(mm.group('ty').split()),
            'val': val,
            'line': line_of(off),
            'scope': '函数内' if any(a <= off <= b for a, b in fn_ranges) else '模块级',
        })
    return items


def main():
    files = sorted(f for f in os.listdir(SRC) if f.endswith('.rs'))
    per_file, cats, scopes = [], {}, {'模块级': 0, '函数内': 0}
    tc = ts = 0
    for f in files:
        items = parse(os.path.join(SRC, f))
        consts = [c for c in items if c['kw'] == 'const']
        statics = [c for c in items if c['kw'] == 'static']
        rows = []
        for c in consts:
            cat, dest = classify(c['name'], c['ty'], c['val'])
            cats[cat] = cats.get(cat, 0) + 1
            scopes[c['scope']] += 1
            rows.append((c, cat, dest))
        tc += len(consts)
        ts += len(statics)
        per_file.append((f, rows, statics))

    L = []
    w = L.append
    w('# docs/CONSTANTS.md')
    w('')
    w('- 基线：`3.0.0` / commit `618bf4a`')
    w('- 状态：数据清单，可直接当迁移勾选表')
    w('- 上游：`docs/ROADMAP.md` 附录 A.3（三类分离与 R1–R5）')
    w('- 取代：旧版 `docs/roadmap/04-附件C-常量表清单.md` 与 `.uploads/…AppOpt-常量表-清单.md`（beta12 基线，声称 197 条、含重复项与分类错误）')
    w('')
    w('本文件按 §0 口径由一次性脚本从 `AppOpt/src/*.rs` 生成（脚本未入库）；表格勿手改，改代码后按 §0 口径重新生成并整体替换。')
    w('')
    w('## 0 生成口径')
    w('')
    w('1. 只统计生产代码：剔除 `#[cfg(test)]` 区块内的 `const` / `static`。')
    w('2. 逐条给出行号（1 起）、类型与**原始值文本**；值超过 70 字符时截断并以 `…` 结尾。')
    w('3. `static`（可变运行时状态）单列，不进常量表，只用于确认「哪些不是常量」。')
    w('4. 归类与去向规则见 `docs/ROADMAP.md` 附录 A.3；分类只决定迁移目标模块，不改变取值。')
    w('')
    w('## 1 现状计数')
    w('')
    w('| 项 | 数量 |')
    w('|---|---|')
    w('| 生产 `const` | **%d** |' % tc)
    w('| 生产 `static`（运行时状态，不迁移） | **%d** |' % ts)
    w('| 内联 `Duration::from_*` 字面量（生产） | 45（30 处在 `const` 定义内、15 处在表达式内） |')
    w('')
    w('| 归类 | 数量 | 去向 |')
    w('|---|---|---|')
    dest_map = {'TIME': '`consts::time`', 'CAP': '`consts::cap`', 'THR': '`consts::thr`',
                'PATH': '`consts::path`', 'ABI': '`sys/abi.rs`（禁止进调参表）',
                'OTHER': '保留原处 / 随类型迁移'}
    for cat in ('TIME', 'CAP', 'THR', 'PATH', 'ABI', 'OTHER'):
        w('| %s | %d | %s |' % (cat, cats.get(cat, 0), dest_map[cat]))
    w('| 合计 | %d | — |' % tc)
    w('')
    w('作用域：模块级 %d 条，函数内 %d 条（函数内 `const` 同样受 R2 约束，迁移时一并搬走）。'
      % (scopes['模块级'], scopes['函数内']))
    w('')
    w('## 2 归类与去向')
    w('')
    w('三类分离（调参 / ABI / 运行时状态）与逐条归类判定规则统一在 `docs/ROADMAP.md` 附录 A.3；本表只按该规则给每条常量的归类与去向。')
    w('')
    w('## 3 已知问题（迁移时顺手处理）')
    w('')
    w('| # | 问题 | 位置 | 处理 |')
    w('|---|---|---|---|')
    w('| 1 | 同名同值的函数内常量重复定义（两处日志节流 5 分钟） | `pmu.rs:405`、`pmu.rs:972` | 合并为 `consts::time` 里一个名字 |')
    w('| 2 | 裸数字时间常量（`TTL_SECS` / `MIN_ALIVE_SECS` / `HIGH_ALIVE_SECS` / `MAX_GAP_SECS` / `SLOW_SCAN_US`） | `auto_assign.rs`、`proc_mode.rs` | 改 `Duration` + `secs()/ms()`，符合 R5 |')
    w('| 3 | `Duration` 常量与内联字面量混用 | `main.rs` 10 处表达式内联 `Duration`，另有 `diag::SUMMARY_GAP`、`pmu::SAMPLE_WINDOW` 等已命名常量 | 表达式内联必须清零（R1） |')
    w('| 4 | 枚举下标常量（`SKIP_ALLOW`…`SKIP_DEMOTE`、`E` / `P` / `HP`） | `sched.rs`、`pmu_allocator.rs` | 改用枚举判别式，避免下标与标签顺序漂移 |')
    w('| 5 | 编译期断言（`const _: () = assert!(size_of::<CpuSet>() == size_of::<cpu_set_t>())`） | `cpuset.rs:529` | 不迁移；它守的是 ABI，留在 `sys/abi.rs` 旁更合适 |')
    w('| 6 | 端口常量 `WEB_PORT` 归入 CAP | `web.rs:34` | 归类 debatable：它是配置面而非容量；迁移时放 `consts::cap` 并在契约里注明 |')
    w('')
    w('## 4 全量清单（按文件）')
    w('')
    w('列含义：常量 / 类型 / 当前值 / 行 / 归类 / 去向 / 作用域。')
    w('')
    for f, rows, statics in per_file:
        if not rows and not statics:
            continue
        w('### `%s`（const %d）' % (f, len(rows)))
        w('')
        if rows:
            w('| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |')
            w('|---|---|---|---|---|---|---|')
            for c, cat, dest in rows:
                val = c['val'].replace('|', '\\|')
                if len(val) > 70:
                    val = val[:67] + '…'
                w('| `%s` | `%s` | `%s` | %d | %s | %s | %s |'
                  % (c['name'], c['ty'], val, c['line'], cat, dest, c['scope']))
            w('')
        if statics:
            w('运行时状态（`static`，不进常量表）：' + '、'.join(
                '`%s: %s`' % (s['name'], s['ty']) for s in statics))
            w('')
    w('## 5 迁移步骤')
    w('')
    w('1. 建 `consts.rs` 与 `sys/abi.rs` 空壳 + `secs()` / `ms()`（`docs/ROADMAP.md` 附录 A.3）。')
    w('2. **按模块搬**：一个 PR 只搬一个文件，调用侧 `use crate::consts::*`；搬完在该文件标题下逐行勾选本表。')
    w('3. 每搬完一个文件跑单测与 `tools/check_src.sh`，行多重集不变。')
    w('4. 最后一步才删各文件里的 `const`（引用全指过去后由编译器找漏）。')
    w('5. 新增常量必须在本表追加一行，并按 §0 口径重新生成本文件。')
    w('')

    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    open(OUT, 'w', encoding='utf-8').write('\n'.join(L))
    print('wrote %s const=%d static=%d cats=%s scopes=%s' % (OUT, tc, ts, cats, scopes))


if __name__ == '__main__':
    main()
