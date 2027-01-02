import {useCallback, useEffect, useState} from 'react'
import Link from 'next/link'
import {useRouter} from 'next/router'
import clsx from 'clsx'

import {Footer} from '@/components/Footer'
import {Navigation} from '@/components/Navigation'
import {Prose} from '@/components/Prose'
import {SiteHeader} from '@/components/SiteHeader'

const navigation = [
    {
        title: 'Start here',
        links: [
            {title: 'Getting started', href: '/docs/getting-started'},
            {title: 'Installation', href: '/docs/installation'},
            {title: 'Core concepts', href: '/docs/core-concepts'},
        ],
    },
    {
        title: 'Checks',
        links: [
            {title: 'TCP', href: '/docs/tcp'},
            {title: 'HTTP', href: '/docs/http'},
            {title: 'DNS', href: '/docs/dns'},
            {title: 'PostgreSQL', href: '/docs/postgres'},
            {title: 'ConfigMaps and Secrets', href: '/docs/k8s_data'},
        ],
    },
    {
        title: 'Writing assertions',
        links: [
            {title: 'Probe pods', href: '/docs/probe-pods'},
            {title: 'Custom validation rules', href: '/docs/custom-validation-rules'},
            {title: 'External data', href: '/docs/external-data'},
            {title: 'Network matrix', href: '/docs/network-matrix'},
            {title: 'Agent check', href: '/docs/agent-check'},
        ],
    },
    {
        title: 'Results',
        links: [
            {title: 'Alerting', href: '/docs/alerting'},
            {title: 'Check metrics', href: '/docs/check-metrics'},
            {title: 'Compliance reporting', href: '/docs/compliance'},
            {title: 'Compliance annotations', href: '/docs/compliance-annotations'},
        ],
    },
    {
        title: 'Contributing',
        links: [
            {title: 'How to contribute', href: '/docs/how-to-contribute'},
            {title: 'Development', href: '/docs/development'},
            {title: 'Architecture', href: '/docs/architecture-guide'},
            {title: 'Testing', href: '/docs/testing'},
            {title: 'Writing plugins', href: '/docs/writing-plugins'},
            {title: 'Releasing', href: '/docs/releasing'},
            {title: 'Roadmap', href: '/docs/roadmap'},
        ],
    },
]

function useTableOfContents(tableOfContents) {
    let [currentSection, setCurrentSection] = useState(tableOfContents[0]?.id)

    let getHeadings = useCallback((tableOfContents) => {
        return tableOfContents
            .flatMap((node) => [node.id, ...node.children.map((child) => child.id)])
            .map((id) => {
                let el = document.getElementById(id)
                if (!el) return

                let style = window.getComputedStyle(el)
                let scrollMt = parseFloat(style.scrollMarginTop)

                let top = window.scrollY + el.getBoundingClientRect().top - scrollMt
                return {id, top}
            })
    }, [])

    useEffect(() => {
        if (tableOfContents.length === 0) return
        let headings = getHeadings(tableOfContents)

        function onScroll() {
            let top = window.scrollY
            let current = headings[0].id
            for (let heading of headings) {
                if (top >= heading.top) {
                    current = heading.id
                } else {
                    break
                }
            }
            setCurrentSection(current)
        }

        window.addEventListener('scroll', onScroll, {passive: true})
        onScroll()
        return () => {
            window.removeEventListener('scroll', onScroll, {passive: true})
        }
    }, [getHeadings, tableOfContents])

    return currentSection
}

export function Layout({children, title, tableOfContents}) {
    let router = useRouter()
    let allLinks = navigation.flatMap((section) => section.links)
    let linkIndex = allLinks.findIndex((link) => link.href === router.pathname)
    let previousPage = allLinks[linkIndex - 1]
    let nextPage = allLinks[linkIndex + 1]
    let section = navigation.find((section) =>
        section.links.find((link) => link.href === router.pathname)
    )
    let currentSection = useTableOfContents(tableOfContents)

    function isActive(section) {
        if (section.id === currentSection) {
            return true
        }
        if (!section.children) {
            return false
        }
        return section.children.findIndex(isActive) > -1
    }

    return (
        <>
            <SiteHeader navigation={navigation}/>

            <div className="relative mx-auto flex max-w-8xl justify-center sm:px-2 lg:px-8 xl:px-12">
                <div className="hidden lg:relative lg:block lg:flex-none">
                    <div className="absolute inset-y-0 right-0 w-[50vw] bg-slate-50 dark:hidden"/>
                    <div
                        className="absolute top-16 bottom-0 right-0 hidden h-12 w-px bg-gradient-to-t from-slate-800 dark:block"/>
                    <div className="absolute top-28 bottom-0 right-0 hidden w-px bg-slate-800 dark:block"/>
                    <div
                        className="sticky top-[4rem] -ml-0.5 h-[calc(100vh-4rem)] overflow-y-auto overflow-x-hidden py-10 pl-0.5">
                        <Navigation
                            navigation={navigation}
                            className="w-64 pr-8 xl:w-72 xl:pr-16"
                        />
                    </div>
                </div>
                <div className="min-w-0 max-w-2xl flex-auto px-4 py-16 lg:max-w-none lg:pr-0 lg:pl-8 xl:px-16">
                    <article>
                        {(title || section) && (
                            <header className="mb-9 space-y-1">
                                {section && (
                                    <p className="font-display text-sm font-medium text-blue-600 dark:text-blue-400">
                                        {section.title}
                                    </p>
                                )}
                                {title && (
                                    <h1 className="font-display text-3xl tracking-tight text-slate-900 dark:text-white">
                                        {title}
                                    </h1>
                                )}
                            </header>
                        )}
                        <Prose>{children}</Prose>
                    </article>
                    <dl className="mt-12 flex border-t border-slate-200 pt-6 dark:border-slate-800">
                        {previousPage && (
                            <div>
                                <dt className="font-display text-sm font-medium text-slate-900 dark:text-white">
                                    Previous
                                </dt>
                                <dd className="mt-1">
                                    <Link
                                        href={previousPage.href}
                                        className="text-base font-semibold text-slate-500 hover:text-slate-600 dark:text-slate-400 dark:hover:text-slate-300"
                                    >
                                        <span aria-hidden="true">&larr;</span> {previousPage.title}
                                    </Link>
                                </dd>
                            </div>
                        )}
                        {nextPage && (
                            <div className="ml-auto text-right">
                                <dt className="font-display text-sm font-medium text-slate-900 dark:text-white">
                                    Next
                                </dt>
                                <dd className="mt-1">
                                    <Link
                                        href={nextPage.href}
                                        className="text-base font-semibold text-slate-500 hover:text-slate-600 dark:text-slate-400 dark:hover:text-slate-300"
                                    >
                                        {nextPage.title} <span aria-hidden="true">&rarr;</span>
                                    </Link>
                                </dd>
                            </div>
                        )}
                    </dl>
                </div>
                <div
                    className="hidden xl:sticky xl:top-[4rem] xl:-mr-6 xl:block xl:h-[calc(100vh-4rem)] xl:flex-none xl:overflow-y-auto xl:py-16 xl:pr-6">
                    <nav aria-labelledby="on-this-page-title" className="w-56">
                        {tableOfContents.length > 0 && (
                            <>
                                <h2
                                    id="on-this-page-title"
                                    className="font-display text-sm font-medium text-slate-900 dark:text-white"
                                >
                                    On this page
                                </h2>
                                <ol role="list" className="mt-4 space-y-3 text-sm">
                                    {tableOfContents.map((section) => (
                                        <li key={section.id}>
                                            <h3>
                                                <Link
                                                    href={`#${section.id}`}
                                                    className={clsx(
                                                        isActive(section)
                                                            ? 'text-blue-600 dark:text-blue-400'
                                                            : 'font-normal text-slate-500 hover:text-slate-700 dark:text-slate-400 dark:hover:text-slate-300'
                                                    )}
                                                >
                                                    {section.title}
                                                </Link>
                                            </h3>
                                            {section.children.length > 0 && (
                                                <ol
                                                    role="list"
                                                    className="mt-2 space-y-3 pl-5 text-slate-500 dark:text-slate-400"
                                                >
                                                    {section.children.map((subSection) => (
                                                        <li key={subSection.id}>
                                                            <Link
                                                                href={`#${subSection.id}`}
                                                                className={
                                                                    isActive(subSection)
                                                                        ? 'text-blue-600 dark:text-blue-400'
                                                                        : 'hover:text-slate-600 dark:hover:text-slate-300'
                                                                }
                                                            >
                                                                {subSection.title}
                                                            </Link>
                                                        </li>
                                                    ))}
                                                </ol>
                                            )}
                                        </li>
                                    ))}
                                </ol>
                            </>
                        )}
                    </nav>
                </div>
            </div>
            <Footer/>
        </>
    )
}
