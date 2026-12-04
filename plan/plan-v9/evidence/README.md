# evidence

本目录存放 v9 的红绿与变异证据，文件名与 `closure.tsv` 的 evidence 列一致。

每份证据至少包含：执行时点（HEAD hash）、命令或测试名、结果（red/green）、关键输出摘要。`closed` 行引用的文件必须真实存在；校验器只查存在性，内容真实性由提交前的冷读复核与 HEAD 锚定保证。
