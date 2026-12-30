# Pending release notes

This file is the source of truth for user-visible changes that have not been published in a numbered BT release. Keep the English and Simplified Chinese sections equivalent. During a release, move every dated entry into the matching official website update page, then restore this file to this empty template.

## English

### 2026-12-30

- Reduced execution time for loops over JSON records, array callbacks with captured values, and small integer recursions. Repeated subproblems in eligible pure recursive functions can reuse results within a single call. Dynamic cases keep normal execution and error reporting.
- Reduced per-request setup and response copying for Web services. Entry files are still checked on each request, and session data remains isolated between requests.

## 简体中文

### 2026-12-30

- 缩短了 JSON 对象数组遍历、带捕获变量的数组回调和小型整数递归的执行时间。符合条件的纯递归函数可在单次调用内复用重复子问题的计算结果。动态情况仍按常规方式执行并报告错误。
- 减少了 Web 服务每次请求的初始化开销和响应复制。每次请求仍会检查入口文件，会话数据继续按请求隔离。
