#!/usr/bin/env bash
set -euo pipefail

changed=$(git status --porcelain --untracked-files=no)
if [[ -z "$changed" ]]; then
    exit 0
fi
message=$(git -c i18n.logOutputEncoding=UTF-8 log -1 --format=%B)
association=()
for label in 关联方案 方案路径 文档版本; do
    field_lines=()
    while IFS= read -r line; do
        line=${line%$'\r'}
        if [[ "$line" == "${label}："* ]]; then field_lines+=("$line"); fi
    done <<< "$message"
    if [[ ${#field_lines[@]} -ne 1 ]]; then
        printf '方案字段缺少、重复或为空：%s\n' "$label" >&2
        exit 1
    fi
    value=${field_lines[0]#*：}
    if [[ -z "${value//[[:space:]]/}" ]]; then
        printf '方案字段为空：%s\n' "$label" >&2
        exit 1
    fi
    association+=("${field_lines[0]}")
done

# Auto-fixes must not collect unrelated untracked files.
git add --update
body=$(printf '变更说明：保存本轮格式与静态检查自动修正。\n验证结果：后续检查按推送流程继续。\n'; printf '%s\n' "${association[@]}")
git -c i18n.commitEncoding=UTF-8 commit -m 'chore: 自动提交格式与静态检查修正' -m "$body"
