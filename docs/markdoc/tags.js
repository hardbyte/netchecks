import { ArchitectureDiagram } from '@/components/ArchitectureDiagram'
import { Callout } from '@/components/Callout'
import { QuickLink, QuickLinks } from '@/components/QuickLinks'
import { VersionNote } from '@/components/VersionNote'

const tags = {
  callout: {
    attributes: {
      title: { type: String },
      type: {
        type: String,
        default: 'note',
        matches: ['note', 'warning', 'beginner'],
        errorLevel: 'critical',
      },
    },
    render: Callout,
  },
  // Says what is different in versions before the given one. The site deploys
  // from `main`, so this also covers features that aren't released yet.
  before: {
    render: VersionNote,
    attributes: {
      version: { type: String, required: true },
    },
  },
  figure: {
    selfClosing: true,
    attributes: {
      src: { type: String },
      alt: { type: String },
      caption: { type: String },
    },
    render: ({ src, alt = '', caption }) => (
      <figure>
        {/* eslint-disable-next-line @next/next/no-img-element */}
        <img src={src} alt={alt} />
        <figcaption>{caption}</figcaption>
      </figure>
    ),
  },
  'quick-links': {
    render: QuickLinks,
  },
  'quick-link': {
    selfClosing: true,
    render: QuickLink,
    attributes: {
      title: { type: String },
      description: { type: String },
      icon: { type: String },
      href: { type: String },
    },
  },
  'architecture-diagram': {
    selfClosing: true,
    render: ArchitectureDiagram,
  },
}

export default tags
