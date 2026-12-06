### v3.4.0-beta17更新日志

- 配置发布代：解析起点记一次代，发布前比对；并发重载时旧结果会被丢弃并留日志，不再可能盖掉更新的配置
- `ThreadOps` / `GroupOps`：线程亲和性与建组 syscall 收敛到两个 trait，真实实现与测试替身同签名
- 建组逻辑补单测：5 步调用顺序、EEXIST 接管、mkdir/chmod/mems 失败短路（不需要 root、不碰真 cpuset）
- 单测 545 通过（较 beta16 +6）
