import { LATEST_RELEASE } from '@/lib/release'

export function Unreleased({ children }) {
  return (
    <div className="my-6 border-l-4 border-amber-500 bg-amber-50 py-3 pl-4 pr-5 text-sm text-amber-950 dark:bg-amber-500/10 dark:text-amber-100 [&_*]:text-inherit [&_p]:my-1">
      <p className="font-semibold">
        Not in {LATEST_RELEASE}, the latest release
      </p>
      {children}
    </div>
  )
}
