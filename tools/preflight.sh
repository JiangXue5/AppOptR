#!/usr/bin/env bash
# 发版前自检：只信文件，不信"我记得"。
# 用法：tools/preflight.sh [版本号]
# 退出码非 0 即不许发版。
set -u
cd "$(dirname "$0")/.." || exit 2

V="${1:-$(sed -n 's/^version=//p' module/module.prop)}"
VC="$(sed -n 's/^versionCode=//p' module/module.prop)"
fail=0
ok()   { printf '  ✓ %s\n' "$1"; }
bad()  { printf '  ✗ %s\n' "$1"; fail=$((fail+1)); }
note() { printf '\n[%s]\n' "$1"; }

note "版本号四处一致"
CT=$(sed -n 's/^version = "\(.*\)"/\1/p' AppOpt/Cargo.toml | head -1)
CL=$(awk '/name = "AppOpt"/{f=1} f&&/^version/{print;exit}' AppOpt/Cargo.lock | sed -n 's/version = "\(.*\)"/\1/p')
JS=$(python3 -c "import json;print(json.load(open('modules_update/AppOpt.json'))['version'])")
JC=$(python3 -c "import json;print(json.load(open('modules_update/AppOpt.json'))['versionCode'])")
[ "$V" = "$CT" ] && ok "module.prop = Cargo.toml ($V)" || bad "module.prop $V ≠ Cargo.toml $CT"
[ "$V" = "$CL" ] && ok "module.prop = Cargo.lock ($V)" || bad "module.prop $V ≠ Cargo.lock $CL"
[ "$V" = "$JS" ] && ok "module.prop = AppOpt.json ($V)" || bad "module.prop $V ≠ AppOpt.json $JS"
[ "$VC" = "$JC" ] && ok "versionCode 一致 ($VC)" || bad "versionCode $VC ≠ AppOpt.json $JC"

note "更新日志有本版条目"
grep -q "### v$V更新日志" modules_update/changelog.md && ok "changelog 含 v$V" || bad "changelog 缺 v$V"
# 设备端 changelog 与仓库权威 CHANGELOG 是两份文件：只查前者会让后者静默断档
# （3.3.8–3.3.12 就是这么丢了五版）。两处都必须有本版，否则不算通过。
grep -qE "^## $V[（(]" CHANGELOG.md && ok "CHANGELOG.md 含 $V" || bad "CHANGELOG.md 缺 $V（权威变更历史断档）"

note "三份模块包内容"
PKGS=("modules_update/线程优化v$V.zip" "dist/AppOpt-$V-arm64-v8a.zip" "dist/AppOpt-$V-x86_64.zip")
for p in "${PKGS[@]}"; do
	[ -f "$p" ] || { bad "缺包 $p"; continue; }
	grep -q '<div id="d-more"></div>' <(unzip -p "$p" webroot/index.html) 2>/dev/null &&
		grep -q 'function paintCfg' <(unzip -p "$p" webroot/index.html) &&
		ok "$(basename "$p"): webroot 是新前端" || bad "$(basename "$p"): webroot 与仓库不一致"
	md5a=$(md5sum web/index.html | cut -d' ' -f1)
	md5b=$(unzip -p "$p" webroot/index.html | md5sum | cut -d' ' -f1)
	[ "$md5a" = "$md5b" ] && ok "$(basename "$p"): index.html 与仓库逐字节一致" || bad "$(basename "$p"): index.html 与仓库不同"
	abi=$(basename "$p" | sed -n 's/.*-\(arm64-v8a\|x86_64\)\.zip/\1/p')
	abis=("$abi")
	[ -z "${abi:-}" ] && abis=(arm64-v8a x86_64)   # 通用包两个 ABI 都要有
	for a in "${abis[@]}"; do
		unzip -p "$p" "bin/$a/AppOpt-ebpf" >/tmp/.pf_ebpf 2>/dev/null
		if [ -s /tmp/.pf_ebpf ] && [ "$(head -c4 /tmp/.pf_ebpf | od -An -tx1 | tr -d ' \n')" = "7f454c46" ] &&
			readelf -h /tmp/.pf_ebpf 2>/dev/null | grep -q 'Linux BPF'; then
			ok "$(basename "$p"): bin/$a/AppOpt-ebpf 有效 ($(wc -c </tmp/.pf_ebpf) B)"
		else
			bad "$(basename "$p"): bin/$a/AppOpt-ebpf 缺失或不是 eBPF ELF"
		fi
		unzip -p "$p" "bin/$a/AppOpt" >/tmp/.pf_usr 2>/dev/null
		want=$([ "$a" = arm64-v8a ] && echo aarch64 || echo 'x86-64')
		readelf -h /tmp/.pf_usr 2>/dev/null | grep -qi "$want" &&
			ok "$(basename "$p"): bin/$a/AppOpt 架构正确" || bad "$(basename "$p"): bin/$a/AppOpt 架构不对"
	done
	unzip -p "$p" module.prop | grep -qx "version=$V" || bad "$(basename "$p"): 包内 module.prop 版本不对"
done

note "用户态二进制带 eBPF 加载器"
# 干净 checkout 上 dist/ 未入库：直接 unzip 会得到一个空文件，下一步就会
# 报「缺符号」，把人引去做符号排查。缺包就说缺包
ARM="dist/AppOpt-$V-arm64-v8a.zip"
if [ ! -f "$ARM" ]; then
	bad "缺包 $ARM：先跑 ./build.sh -a all（--skip-ebpf 会复用 prebuilt）再自检"
else
	unzip -p "$ARM" bin/arm64-v8a/AppOpt >/tmp/.pf_bin
	python3 - <<'PY'
d=open('/tmp/.pf_bin','rb').read()
need=["TARGET_COMM_MAP","APPLIED_MAP","eBPF 从"]
missing=[k for k in need if d.count(k.encode())==0]
print(("  ✓ 含 %s" % " / ".join(need)) if not missing else ("  ✗ 缺符号 %s" % missing))
raise SystemExit(1 if missing else 0)
PY
[ $? -ne 0 ] && fail=$((fail+1))
fi

note "前端测试与内联脚本语法"
node tools/test_web.mjs >/tmp/.pf_web 2>&1 && ok "$(tail -1 /tmp/.pf_web)" || bad "前端测试失败: $(tail -2 /tmp/.pf_web | tr '\n' ' ')"
node tools/test_views.mjs >/tmp/.pf_views 2>&1 && ok "$(tail -1 /tmp/.pf_views)" || bad "视图渲染冒烟失败: $(tail -2 /tmp/.pf_views | tr '\n' ' ')"
python3 - <<'PY'
import re
s=open('web/index.html').read()
open('/tmp/.pf_js','w').write(re.findall(r'<script>(.*?)</script>', s, re.S)[-1])
css=re.search(r'<style>(.*?)</style>', s, re.S).group(1)
print("  ✓ CSS 括号配平" if css.count('{')==css.count('}') else "  ✗ CSS 括号不配平")
raise SystemExit(0 if css.count('{')==css.count('}') else 1)
PY
[ $? -ne 0 ] && fail=$((fail+1))
node --check /tmp/.pf_js && ok "内联 JS 语法通过" || bad "内联 JS 语法失败"

note "AppOpt.json 指向存在的包"
URL=$(python3 -c "import json,urllib.parse;print(urllib.parse.unquote(json.load(open('modules_update/AppOpt.json'))['zipUrl'].rsplit('/',1)[-1]))")
[ -f "modules_update/$URL" ] && ok "zipUrl → $URL 存在" || bad "zipUrl 指向不存在的 $URL"

echo
if [ "$fail" -eq 0 ]; then echo "自检通过（0 项失败）"; else echo "自检失败：$fail 项"; fi
exit $((fail>0))
