'use client'

/**
 * `(app)` 段的错误边界（M57）：段内页面渲染期抛错时，收敛为“本页加载失败，重试”，
 * 而不是整段路由白屏。Next.js App Router 会在出错的段上渲染这个组件，并传入 `reset()`。
 */
export default function AppError({
  reset,
}: {
  error: Error & { digest?: string }
  reset: () => void
}) {
  return (
    <div style={{ padding: 48, textAlign: 'center' }}>
      <h2>本页加载失败</h2>
      <p style={{ color: 'var(--semi-color-text-2)' }}>
        页面渲染时出了点问题，可能是服务端返回的数据格式不对。点重试可重新加载本页。
      </p>
      <button type="button" onClick={() => reset()}>
        重试
      </button>
    </div>
  )
}
