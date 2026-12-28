#!/usr/bin/env sh
set -eu

MODE="${1:-all}"
ROWS="$(tput lines 2>/dev/null || echo 30)"

cleanup() {
    printf '\033[?1049l\033[0m\n'
}
trap cleanup INT TERM

banner() {
    printf '\n\033[1;36m========== %s ==========\033[0m\n' "$1"
}

fill_screen() {
    i=1
    target=$((ROWS + 4))
    while [ "$i" -le "$target" ]; do
        printf '\033[2m[init %02d/%02d] 填充首屏，让后续输出触发滚屏...\033[0m\n' "$i" "$target"
        i=$((i + 1))
    done
    sleep 0.4
}

# 1. 慢速单行：最容易肉眼分辨每一行 ~100ms 的平滑上滑 & 顶部滚出不闪白
test_slow() {
    banner "1/5 慢速单行上屏（每 0.28s 一行，观察顶部和底部平滑滑入）"
    i=1
    while [ "$i" -le 18 ]; do
        color=$((31 + (i % 6)))
        printf '\033[%dm[SLOW  #%02d]\033[0m ▓▓▓▓▓▓▓▓ 平滑滚动测试行 — 观察整屏丝滑上移，顶部无闪白\n' "$color" "$i"
        sleep 0.28
        i=$((i + 1))
    done
    sleep 0.6
}

# 2. 流式吐字：模拟 AI Agent / LLM 逐词输出 + 自动换行滚屏
test_stream() {
    banner "2/5 流式吐字（模拟 Agent 连续输出并跨行滚屏）"
    line=1
    while [ "$line" -le 12 ]; do
        printf '\033[32m[AGENT #%02d]\033[0m ' "$line"
        w=1
        while [ "$w" -le 10 ]; do
            printf 'token_%02d ' "$w"
            sleep 0.035
            w=$((w + 1))
        done
        printf '\n'
        line=$((line + 1))
    done
    sleep 0.6
}

# 3. 多行突发：每次突增 3 行，测试连续叠加 & 上限 5 行封顶
test_burst() {
    banner "3/5 多行突发（每 0.22s 输出 3 行，观察平滑追赶不掉队）"
    b=1
    while [ "$b" -le 10 ]; do
        printf '\033[33m[BURST %02d.1]\033[0m compiling crate alpha...\n' "$b"
        printf '\033[33m[BURST %02d.2]\033[0m compiling crate beta...\n' "$b"
        printf '\033[33m[BURST %02d.3]\033[0m finished batch %02d\n' "$b" "$b"
        sleep 0.22
        b=$((b + 1))
    done
    sleep 0.6
}

# 4. 高速刷屏：验证大流量自动封顶/直跳，停下后立刻落位无残留拖影
test_flood() {
    banner "4/5 高速刷屏（200 行瞬间输出，应立刻跟上且停下后无拖影）"
    sleep 0.5
    i=1
    while [ "$i" -le 200 ]; do
        printf '[FLOOD #%03d] 0123456789abcdef0123456789abcdef0123456789abcdef\n' "$i"
        i=$((i + 1))
    done
    printf '\033[1;32m[FLOOD DONE] 刷屏结束：应立刻静止落位\033[0m\n'
    sleep 0.8
}

# 5. 备用屏对照：验证 vim/htop 类全屏 TUI 不受平滑滚动影响
test_alt() {
    banner "5/5 备用屏测试（1.5s 后自动退出，验证 ALT_SCREEN 不抖动）"
    sleep 0.5
    printf '\033[?1049h\033[2J\033[H'
    i=1
    while [ "$i" -le $((ROWS + 6)) ]; do
        printf '\033[35m[ALT SCREEN #%02d]\033[0m 备用屏内应为直接跳转，退出后主屏位置无错乱\n' "$i"
        sleep 0.05
        i=$((i + 1))
    done
    sleep 0.4
    printf '\033[?1049l'
    printf '\033[1;32m[ALT DONE] 已恢复主屏\033[0m\n'
}

fill_screen
case "$MODE" in
    slow)   test_slow ;;
    stream) test_stream ;;
    burst)  test_burst ;;
    flood)  test_flood ;;
    alt)    test_alt ;;
    all)
        test_slow
        test_stream
        test_burst
        test_flood
        test_alt
        ;;
    *)
        printf '用法: sh %s [all|slow|stream|burst|flood|alt]\n' "$0" >&2
        exit 1
        ;;
esac

printf '\n\033[1;36m提示：\033[0m可在「设置 → 终端 → 会话与缓冲 → 平滑滚动输出」切换开关后重跑对比效果。\n'
