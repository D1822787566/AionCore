$ErrorActionPreference = "Stop"
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$OutputEncoding = [Console]::OutputEncoding

$changed = git status --porcelain --untracked-files=no
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
if ([string]::IsNullOrWhiteSpace(($changed -join "`n"))) { exit 0 }

$message = @(git -c i18n.logOutputEncoding=UTF-8 log -1 --format=%B)
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$association = foreach ($label in @("关联方案", "方案路径", "文档版本")) {
    $prefix = "${label}："
    $fieldLines = @($message | Where-Object { $_.StartsWith($prefix) })
    if ($fieldLines.Count -ne 1 -or [string]::IsNullOrWhiteSpace($fieldLines[0].Substring($prefix.Length))) {
        throw "方案字段缺少、重复或为空：$label"
    }
    $fieldLines[0]
}

# Auto-fixes must not collect unrelated untracked files.
git add --update
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$body = "变更说明：保存本轮格式与静态检查自动修正。`n验证结果：后续检查按推送流程继续。`n" + ($association -join "`n")
git -c i18n.commitEncoding=UTF-8 commit -m "chore: 自动提交格式与静态检查修正" -m $body
exit $LASTEXITCODE
