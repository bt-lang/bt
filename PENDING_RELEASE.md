# Pending release notes

This file is the source of truth for user-visible changes that have not been published in a numbered BT release. Keep the English and Simplified Chinese sections equivalent. During a release, move every dated entry into the matching official website update page, then restore this file to this empty template.

## English

- 2026-12-29: Read current Unix timestamps and subsecond components without a local time-zone lookup when the date is used only for the immediate read. Reduce temporary storage and copying in array filters. Top-level anonymous functions now retain their defining code when passed as arguments, returned or stored in containers, preventing incorrect calls and missing-function errors.

<!-- Add dated release-note entries here. -->

## 简体中文

- 2026-12-29：直接读取当前 Unix 时间戳或秒内的毫秒、微秒、纳秒分量时，省去临时日期对象的本地时区查询。减少数组筛选时的临时存储和复制。顶层匿名函数作为参数传递、返回或存入容器后，仍使用定义它的代码，避免调用错误的函数或提示找不到函数。

<!-- Add dated release-note entries here. -->
