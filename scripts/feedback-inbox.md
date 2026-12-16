# 哈DM 试用反馈收件箱

在仓库根目录运行，使用 Python 3 标准库。下列命令将收到的 JSON 文件导入本地 SQLite，并按收件时间查看报告。默认数据库是当前工作目录的 hadm-feedback.sqlite3，可用 --db 指定私有存储路径。

~~~powershell
python scripts/feedback-inbox.py --import-files ./report.json
python scripts/feedback-inbox.py --list
~~~

## 在线接收

在接收服务器执行 python feedback-inbox.py --port 8787。用现有 HTTPS 反向代理将 /v1/feedback 的 OPTIONS、POST 转发到 127.0.0.1:8787，保留 Origin，限制请求频率和请求体大小（16 KiB）。仅本机命令行可查看报告。应用日志省略请求内容与来源地址，代理日志和数据库按业务保留期限管理。

用实际对外地址替换示例域名，在 Windows 仓库根目录执行以下命令。构建脚本会将接收地址和对应的连接权限编入应用。省略 -FeedbackUrl 时，用户通过复制或保存报告参与。

~~~powershell
pwsh -File scripts/build-installer.ps1 -FeedbackUrl https://feedback.example.org/v1/feedback
~~~

发送前可预览。接收端校验字段、写入数据库，再返回与报告一致的 id。重复提交相同报告只保存一次，相同编号但内容不同的请求会被拒绝。
