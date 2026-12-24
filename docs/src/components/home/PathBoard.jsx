import clsx from 'clsx'

// One probe run of the `payments-egress` assertion shown further down the page.
const paths = [
  {
    host: 'ledger-db.payments',
    port: 5432,
    expected: 'pass',
    connected: true,
    note: 'The app needs its database.',
  },
  {
    host: '169.254.169.254',
    port: 80,
    expected: 'fail',
    connected: false,
    note: 'Cloud metadata service. Blocked, as declared.',
  },
  {
    host: '1.1.1.1',
    port: 443,
    expected: 'fail',
    connected: true,
    note: 'Internet egress should be blocked, but the connection opened.',
  },
]

function Wire({ connected, ok }) {
  let tone = ok
    ? 'bg-emerald-600 dark:bg-emerald-400'
    : 'bg-red-600 dark:bg-red-400'

  return (
    <div aria-hidden="true" className="relative h-4 w-full">
      <span className="absolute inset-x-0 top-1/2 border-t-2 border-dashed border-slate-300 dark:border-slate-700" />
      <span
        className={clsx(
          'wire absolute left-0 top-1/2 h-0.5',
          tone,
          connected ? 'w-full' : 'w-1/2',
        )}
      />
      <span
        className={clsx(
          'absolute top-1/2 -translate-y-1/2',
          tone,
          connected
            ? 'right-0 h-2.5 w-2.5 rounded-full'
            : 'left-1/2 h-4 w-1 -translate-x-1/2',
        )}
      />
    </div>
  )
}

export function PathBoard() {
  return (
    <figure className="mt-14 border-y border-slate-300 dark:border-slate-700">
      <div className="grid md:grid-cols-[11rem_1fr]">
        <div className="flex flex-col justify-center border-b border-slate-300 py-5 dark:border-slate-700 md:border-b-0 md:border-r md:pr-6">
          <p className="text-sm text-slate-600 dark:text-slate-400">
            Probe pod
          </p>
          <p className="font-mono text-sm font-semibold text-slate-900 dark:text-white">
            app: payments
          </p>
        </div>
        <ul
          role="list"
          className="divide-y divide-slate-200 dark:divide-slate-800"
        >
          {paths.map((path) => {
            let ok = path.connected === (path.expected === 'pass')
            return (
              <li
                key={path.host}
                className={clsx(
                  'grid grid-cols-[1fr_auto] items-center gap-x-6 gap-y-2 py-5 md:pr-4 lg:grid-cols-[minmax(6rem,1fr)_23rem_9rem_4rem]',
                  !ok && 'bg-red-50 dark:bg-red-500/10',
                )}
              >
                <div className="col-span-2 lg:col-span-1">
                  <Wire connected={path.connected} ok={ok} />
                </div>
                <div className="col-span-2 px-3 lg:col-span-1 lg:px-0">
                  <p className="font-mono text-base font-semibold text-slate-900 dark:text-white">
                    {path.host}:{path.port}
                  </p>
                  <p className="text-sm text-slate-600 dark:text-slate-400">
                    {path.note}
                  </p>
                </div>
                <p className="px-3 font-mono text-sm text-slate-600 dark:text-slate-400 lg:px-0">
                  expected: {path.expected}
                </p>
                <p
                  className={clsx(
                    'px-3 text-right font-mono text-sm font-bold lg:px-0',
                    ok
                      ? 'text-emerald-700 dark:text-emerald-400'
                      : 'text-red-700 dark:text-red-400',
                  )}
                >
                  {ok ? 'PASS' : 'FAIL'}
                </p>
              </li>
            )
          })}
        </ul>
      </div>
      <figcaption className="border-t border-slate-300 py-3 text-sm text-slate-600 dark:border-slate-700 dark:text-slate-400">
        Example run. With <code className="font-mono">expected: fail</code>, a
        rule passes only when the connection doesn&apos;t succeed.
      </figcaption>
    </figure>
  )
}
