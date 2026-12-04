/**
 * 文件名模板校验的回归测试：前端白名单与 chrono 0.4.45 的 StrftimeItems 对齐，
 * 消除「后端认、前端拦」的误报，并锁住 app / web 两份镜像的逐样例一致。
 *
 * 运行命令：
 *   node --test app/lib/__tests__/filename-template.test.ts
 *
 * 直接 dynamic import 两份实现，不经由任何框架或共享规范文件。
 */
import { describe, it } from 'node:test'
import assert from 'node:assert/strict'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { dirname, resolve } from 'node:path'

const here = dirname(fileURLToPath(import.meta.url))
const appImpl = await import(pathToFileURL(resolve(here, '../filename-template.ts')).href)
const webImpl = await import(pathToFileURL(resolve(here, '../../../web/src/lib/filename-template.ts')).href)

const validateApp = appImpl.validateFilenameTemplate
const validateWeb = webImpl.validateFilenameTemplate

// 每条样例：[模板, 是否应通过]
const CASES: Array<[string, boolean]> = [
  // chrono 新增/补齐的写法，应通过
  ['%q', true],
  ['%+', true],
  ['%3f', true],
  ['%6f', true],
  ['%9f', true],
  ['%:z', true],
  ['%::z', true],
  ['%:::z', true],
  // 非法的占位符 / 写法，应被拦下
  ['%Q', false],
  ['%', false],
  ['abc%', false],
  ['%:x', false],
  ['{unknown}', false],
  ['{streamer', false],
  // 字面量与已有占位符，应通过
  ['}', true],
  ['{title}', true],
  ['{streamer}-{title}', true],
  ['%Y-%m-%d', true],
]

describe('validateFilenameTemplate 与 chrono 0.4.45 对齐', () => {
  for (const [template, shouldPass] of CASES) {
    it(`${JSON.stringify(template)} ${shouldPass ? '通过' : '被拦下'}`, () => {
      assert.equal(
        validateApp(template) === null,
        shouldPass,
        `app 实现：${JSON.stringify(template)}`,
      )
    })
  }
})

describe('app / web 两份镜像逐样例等价', () => {
  for (const [template] of CASES) {
    it(`${JSON.stringify(template)} 结果一致`, () => {
      assert.equal(
        validateApp(template),
        validateWeb(template),
        `模板 ${JSON.stringify(template)} 的两份实现结果不同`,
      )
    })
  }
})
