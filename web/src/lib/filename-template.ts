/**
 * 文件名模板（`filename_prefix`）的前端校验。
 *
 * 后端规则（以后端为准，保存时后端会再校验）：
 * - 时间占位符：`crates/biliup/src/downloader/util.rs::validate_filename_template`，
 *   用 chrono 的 `StrftimeItems` 判定——非法占位符（`%Q`、行尾单个 `%`）即拒绝，
 *   字面量 `%` 必须写成 `%%`；
 * - 花括号占位符：`crates/biliup-cli/src/server/common/util.rs::Recorder::template_with`，
 *   只替换 `{streamer}` / `{title}` / `{url}`；其它花括号写法后端原样留在文件名里，
 *   不报错，也不要求模板必须含 `{streamer}`。
 *
 * 前端防误填（比后端更严，**不追求与后端完全一致**）：
 * - 只认上面三个花括号占位符，其它写法（例如未知的 {???}）一律拦下，多半是手误；
 * - 未闭合的 `{` 拦下；孤立的 `}` 是字面量，后端同样原样保留，这里不拦。
 * 前端拦下的模板后端未必会拒绝，反之亦然——真正的判定以保存时后端的返回为准。
 *
 * 空串 / null 表示“不填、用默认”，不校验。
 *
 * 与 `app/lib/filename-template.ts` 同规则：`web/` 是独立的 Vite 工程，
 * 不能直接 import Next 侧的模块，所以这里保留一份镜像（两处有任何规则变化要一起改）。
 */

/**
 * chrono 支持的 strftime 转换字母（`%%`、`%:z` 系列与精度修饰符另外处理）。
 * 与 chrono 0.4.45 的 StrftimeItems 对齐：`%q`、`%+` 等后端也认的写法一并收录。
 */
const STRFTIME_LETTERS = new Set('YCymdeHkIlPpMSfRTXxcDFvhbBaAwujUWGgVstnzrZq+'.split(''))

/** `template_with` 会替换的花括号占位符。 */
const BRACE_PLACEHOLDERS = new Set(['streamer', 'title', 'url'])

/**
 * 校验一条文件名模板：通过返回 null，否则返回一句可直接展示给用户的错误原因。
 * 纯函数，不依赖任何框架，可直接单测。
 */
export function validateFilenameTemplate(value: string | null | undefined): string | null {
  if (value == null || value === '') return null

  const braces = [...value.matchAll(/\{([^}]*)\}/g)]
  // 把成对的花括号整体剔掉，剩下的 `{` 就是没有闭合的（孤立的 `}` 留着，按字面量处理）。
  // `{{streamer}` 这种嵌套写法也归为未闭合：占位符名里不该再出现 `{`。
  let rest = ''
  let last = 0
  let nested = false
  for (const match of braces) {
    const index = match.index ?? 0
    rest += value.slice(last, index)
    last = index + match[0].length
    if (match[1].includes('{')) nested = true
  }
  rest += value.slice(last)
  if (nested || rest.includes('{')) {
    return '文件名模板里的花括号未闭合：检查 {streamer} / {title} 是否少了 }'
  }
  for (const match of braces) {
    if (!BRACE_PLACEHOLDERS.has(match[1])) {
      return `不支持的占位符 {${match[1]}}：只支持 {streamer} / {title} / {url}`
    }
  }

  for (let i = 0; i < value.length; i++) {
    if (value[i] !== '%') continue
    const start = i
    let j = i + 1
    if (j >= value.length) return '行尾单个 % 无效：要输出字面量 % 请写 %%'
    const badSpec = () =>
      `不支持的时间占位符 ${value.slice(start, j + 1)}：可用写法如 %Y-%m-%dT%H_%M_%S，字面量 % 请写 %%`
    if (value[j] === '%') {
      i = j
      continue
    }
    // 修饰符：%-d / %_d / %0d / %#z 这类写法
    if ('-_0^#'.includes(value[j])) j++
    // %.3f / %.6f / %.9f / %.f 这类带小数点的纳秒
    if (value[j] === '.') {
      j++
      while (j < value.length && value[j] >= '0' && value[j] <= '9') j++
    }
    // %3f / %6f / %9f 这类不带小数点的定长纳秒（chrono 要求数字后紧跟 f）
    if ('369'.includes(value[j])) {
      if (value[j + 1] !== 'f') return badSpec()
      j++
    }
    // %:z / %::z / %:::z 这类带冒号的时区，按 chrono 的最长匹配消费
    if (value[j] === ':') {
      const remainder = value.slice(j + 1)
      if (remainder.startsWith('::z')) j += 3
      else if (remainder.startsWith(':z')) j += 2
      else if (remainder.startsWith('z')) j += 1
      else return badSpec()
      i = j
      continue
    }
    if (j >= value.length) return '行尾单个 % 无效：要输出字面量 % 请写 %%'
    const letter = value[j]
    if (!STRFTIME_LETTERS.has(letter)) return badSpec()
    i = j
  }
  return null
}
