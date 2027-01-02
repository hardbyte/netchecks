import Head from 'next/head'
import Link from 'next/link'

import { Fence } from '@/components/Fence'
import { Footer } from '@/components/Footer'
import { PathBoard } from '@/components/home/PathBoard'
import { SiteHeader } from '@/components/SiteHeader'

const title = 'Netchecks: test what your network policies actually block'
const description =
  'An open source Kubernetes operator that runs scheduled connection tests inside your cluster and reports when traffic can do something you said it should not.'

const assertion = `apiVersion: netchecks.io/v1
kind: NetworkAssertion
metadata:
  name: payments-egress
  namespace: payments
spec:
  schedule: "*/10 * * * *"
  template:
    metadata:
      labels:
        app: payments
  rules:
    - name: ledger-reachable
      type: tcp
      host: ledger-db.payments
      port: 5432
      expected: pass
    - name: metadata-blocked
      type: tcp
      host: 169.254.169.254
      port: 80
      expected: fail
    - name: internet-blocked
      type: tcp
      host: 1.1.1.1
      port: 443
      expected: fail`

const report = `NAME              PASS   FAIL   WARN   ERROR   SKIP   AGE
payments-egress   2      1                            10m`

const result = `results:
  - rule: internet-blocked
    category: tcp
    result: fail
    properties:
      data: '{"connected":true,"endTimestamp":"...","error":null,...}'`

const install = `helm repo add netchecks https://hardbyte.github.io/netchecks
helm upgrade --install netchecks netchecks/netchecks \\
  -n netchecks --create-namespace`

const cli = `pip install netcheck
netcheck http --url https://example.com`

const failures = [
  {
    title: 'Nothing enforces it',
    body: 'Kubernetes accepts a NetworkPolicy even when the installed network plugin does not implement them. The object is there and all traffic still flows.',
  },
  {
    title: 'It selects the wrong pods',
    body: 'Someone renames a label and the policy now matches no pods. No error is raised, because an empty selection is valid.',
  },
  {
    title: 'Another policy opens the path',
    body: 'Kubernetes combines the allow rules of every NetworkPolicy on a pod. A broad one added later widens access for every pod it selects.',
  },
]

const checks = [
  {
    type: 'tcp',
    question: 'Can this pod open a connection to that host and port?',
    href: '/docs/tcp',
  },
  {
    type: 'http',
    question:
      'Does the request get through, and is the response what you expect?',
    href: '/docs/http',
  },
  {
    type: 'dns',
    question: 'Which names resolve, and through which servers?',
    href: '/docs/dns',
  },
  {
    type: 'postgres, postgres-grants',
    question: 'What can this database role read, change or truncate?',
    href: '/docs/postgres',
  },
  {
    type: 'internal',
    question: 'Does a ConfigMap or Secret hold the value it should?',
    href: '/docs/k8s_data',
  },
]

const limits = [
  {
    title: 'The probe is a separate pod',
    body: 'Give it the labels your policies select on and the service account of the workload it stands in for, so the same policies apply to it.',
  },
  {
    title: 'A service that is down also can’t be reached',
    body: 'Pair each blocked rule with a rule that reaches the same destination from somewhere that is allowed to.',
  },
  {
    title: 'Results are as fresh as your schedule',
    body: 'A path that opens between two runs shows up at the next one.',
  },
]

const link =
  'font-semibold text-blue-700 underline decoration-blue-300 underline-offset-4 hover:decoration-blue-700 dark:text-blue-300 dark:decoration-blue-700 dark:hover:decoration-blue-300'
const heading =
  'font-display text-3xl tracking-tight text-slate-900 dark:text-white'
const body = 'text-base leading-7 text-slate-700 dark:text-slate-300'

function Section({ id, children, tinted }) {
  return (
    <section
      aria-labelledby={id}
      className={tinted ? 'bg-slate-50 dark:bg-slate-950/40' : undefined}
    >
      <div className="mx-auto max-w-8xl px-4 py-16 sm:px-6 sm:py-20 lg:px-8 xl:px-12">
        {children}
      </div>
    </section>
  )
}

function PointList({ items }) {
  return (
    <dl className="grid gap-x-12 gap-y-8 md:grid-cols-3">
      {items.map((item) => (
        <div key={item.title}>
          <dt className="font-display text-lg text-slate-900 dark:text-white">
            {item.title}
          </dt>
          <dd className={`mt-2 ${body}`}>{item.body}</dd>
        </div>
      ))}
    </dl>
  )
}

export default function IndexPage() {
  return (
    <>
      <Head>
        <title>{title}</title>
        <meta key="description" name="description" content={description} />
        <meta key="og:title" property="og:title" content={title} />
        <meta
          key="og:description"
          property="og:description"
          content={description}
        />
      </Head>
      <SiteHeader />
      <main>
        <div className="mx-auto max-w-8xl px-4 pb-16 pt-14 sm:px-6 sm:pb-20 sm:pt-20 lg:px-8 xl:px-12">
          <h1 className="max-w-4xl text-balance font-display text-4xl tracking-tight text-slate-900 dark:text-white sm:text-6xl sm:leading-[1.08]">
            Test what your network policies actually block
          </h1>
          <p className="mt-6 max-w-2xl text-lg leading-8 text-slate-700 dark:text-slate-300">
            Netchecks is an open source Kubernetes operator. You declare which
            connections should work and which shouldn&apos;t. It tries them on a
            schedule, from inside the cluster, and reports any that don&apos;t
            match.
          </p>
          <div className="mt-8 flex flex-wrap items-center gap-x-7 gap-y-4">
            <Link
              href="/docs/getting-started"
              className="rounded-md bg-blue-600 px-5 py-2.5 text-base font-semibold leading-6 text-white hover:bg-blue-700"
            >
              Get started
            </Link>
            <Link href="https://github.com/hardbyte/netchecks" className={link}>
              View the source
            </Link>
          </div>
          <PathBoard />
        </div>

        <Section id="declare" tinted>
          <div className="grid gap-12 lg:grid-cols-2">
            <div className="min-w-0">
              <h2 id="declare" className={heading}>
                Declare the paths
              </h2>
              <p className={`mt-4 max-w-xl ${body}`}>
                A <code className="font-mono text-sm">NetworkAssertion</code>{' '}
                lists the connections to try, the schedule, and the labels the
                probe pod should carry. Keep it in Git next to the policy it
                tests.
              </p>
              <div className="mt-6">
                <Fence language="yaml">{assertion}</Fence>
              </div>
            </div>
            <div className="min-w-0">
              <h2 className={heading}>Read the result</h2>
              <p className={`mt-4 max-w-xl ${body}`}>
                Each run updates a{' '}
                <code className="font-mono text-sm">PolicyReport</code> in the
                same namespace, the report format Kyverno also uses.
              </p>
              <div className="mt-6">
                <Fence language="shell">
                  kubectl get policyreport -n payments
                </Fence>
                <div className="mt-2">
                  <Fence language="text" copyable={false}>
                    {report}
                  </Fence>
                </div>
              </div>
              <p className={`mt-6 max-w-xl ${body}`}>
                Each rule keeps what the probe saw, so you can tell why it
                failed.
              </p>
              <div className="mt-4">
                <Fence language="yaml">{result}</Fence>
              </div>
              <h3 className="mt-10 font-display text-xl text-slate-900 dark:text-white">
                Then send it somewhere
              </h3>
              <p className={`mt-3 max-w-xl ${body}`}>
                Turn on Policy Reporter, an optional part of the Helm chart, to
                get results as Prometheus metrics you can alert on. The operator
                can also export its own metrics over OpenTelemetry.
              </p>
              <p className="mt-4">
                <Link href="/docs/alerting" className={link}>
                  Set up alerts
                </Link>
              </p>
            </div>
          </div>
        </Section>

        <Section id="why">
          <h2 id="why" className={`max-w-2xl ${heading}`}>
            How a policy that looks right lets traffic through
          </h2>
          <div className="mt-10">
            <PointList items={failures} />
          </div>
          <p className={`mt-10 max-w-2xl ${body}`}>
            Netchecks doesn&apos;t read your policies. It opens connections, so
            the same assertion works for NetworkPolicy, Cilium or a firewall
            outside the cluster.
          </p>
        </Section>

        <Section id="checks" tinted>
          <h2 id="checks" className={heading}>
            What you can check
          </h2>
          <ul
            role="list"
            className="mt-8 divide-y divide-slate-200 border-y border-slate-200 dark:divide-slate-800 dark:border-slate-800"
          >
            {checks.map((check) => (
              <li
                key={check.type}
                className="grid gap-x-8 gap-y-1 py-4 md:grid-cols-[17rem_1fr] md:items-baseline"
              >
                <Link
                  href={check.href}
                  className={`w-fit font-mono text-sm ${link}`}
                >
                  {check.type}
                </Link>
                <span className={body}>{check.question}</span>
              </li>
            ))}
          </ul>
          <p className={`mt-6 max-w-2xl ${body}`}>
            Need something more specific? Write the pass condition yourself as a{' '}
            <Link href="/docs/custom-validation-rules" className={link}>
              CEL expression
            </Link>{' '}
            over the response.
          </p>
        </Section>

        <Section id="limits">
          <h2 id="limits" className={heading}>
            What a result does and doesn&apos;t tell you
          </h2>
          <div className="mt-10">
            <PointList items={limits} />
          </div>
        </Section>

        <Section id="install" tinted>
          <div className="grid gap-12 lg:grid-cols-2">
            <div className="min-w-0">
              <h2 id="install" className={heading}>
                Install the operator
              </h2>
              <div className="mt-6">
                <Fence language="shell">{install}</Fence>
              </div>
              <p className={`mt-4 ${body}`}>
                <Link href="/docs/getting-started" className={link}>
                  Write your first assertion
                </Link>{' '}
                or read the{' '}
                <Link
                  href="https://github.com/hardbyte/netchecks/releases/latest"
                  className={link}
                >
                  latest release notes
                </Link>
                .
              </p>
            </div>
            <div className="min-w-0">
              <h2 className={heading}>Or try one check from a terminal</h2>
              <div className="mt-6">
                <Fence language="shell">{cli}</Fence>
              </div>
              <p className={`mt-4 ${body}`}>
                The probe is a Python command line tool that also runs outside
                Kubernetes and prints JSON.
              </p>
            </div>
          </div>
        </Section>

        <Section id="compliance">
          <div className="max-w-2xl">
            <h2 id="compliance" className={heading}>
              Reporting for audits
            </h2>
            <p className={`mt-4 ${body}`}>
              The operator and command line tool are free and open source under
              the Apache 2.0 license. Compliance Pro is a paid add-on that maps
              your assertions to controls in the CIS Kubernetes Benchmark, PCI
              DSS v4 and SOC 2, and exports a report.
            </p>
            <p className="mt-4">
              <Link href="/docs/compliance" className={link}>
                About Compliance Pro
              </Link>
            </p>
          </div>
        </Section>
      </main>
      <Footer />
    </>
  )
}

IndexPage.getLayout = (page) => page
