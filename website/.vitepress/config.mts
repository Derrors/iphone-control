import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { defineConfig, type HeadConfig } from 'vitepress'

const repo = 'https://github.com/Derrors/iphone-control'
const siteUrl = 'https://derrors.github.io/iphone-control'
const zhDescription = '在 Linux 或 macOS 上通过 USB 或 Wi-Fi 控制真实 iPhone / iPad，以 MCP 工具交给 AI agent'
const enDescription = 'Control real iPhones and iPads over USB or Wi-Fi from Linux or macOS and hand them to AI agents as MCP tools'

const appVersion = (() => {
  try {
    const toml = readFileSync(resolve(__dirname, '../../Cargo.toml'), 'utf-8')
    const match = toml.match(/\[workspace\.package\][\s\S]*?version\s*=\s*"([^"]+)"/)
    return match?.[1] ?? '0.5.4'
  } catch {
    return '0.5.4'
  }
})()

// https://vitepress.dev/reference/site-config
export default defineConfig({
  // 发布到 GitHub Pages：https://derrors.github.io/iphone-control/
  base: '/iphone-control/',
  title: 'iphone-control',
  description: zhDescription,
  head: [
    ['link', { rel: 'icon', type: 'image/svg+xml', href: '/iphone-control/logo.svg?v=crab1' }],
    ['link', { rel: 'alternate icon', type: 'image/png', href: '/iphone-control/iphone-control.png?v=crab1' }],
    ['meta', { name: 'theme-color', content: '#F04A1E' }],
    ['meta', { name: 'google-site-verification', content: 'osmFcLITb1PweI3KahdAMaFgUk7PKR2EXa55JZtN9Co' }],
  ],
  lastUpdated: true,
  cleanUrls: true,
  sitemap: {
    hostname: `${siteUrl}/`,
  },

  transformHead({ pageData }) {
    if (pageData.isNotFound) return []
    const isEn = pageData.relativePath.startsWith('en/')
    const relUrl = pageData.relativePath
      .replace(/(^|\/)index\.md$/, '$1')
      .replace(/\.md$/, '')
    const baseRel = isEn ? relUrl.replace(/^en\//, '') : relUrl
    const zhUrl = `${siteUrl}/${baseRel}`
    const enUrl = `${siteUrl}/en/${baseRel}`
    const canonical = `${siteUrl}/${relUrl}`
    const title =
      pageData.relativePath === 'en/index.md'
        ? 'iphone-control — Let AI agents use a real iPhone'
        : pageData.relativePath === 'index.md'
          ? 'iphone-control — 让 AI agent 操作真实的 iPhone'
          : pageData.title
            ? `${pageData.title} | iphone-control`
            : 'iphone-control'
    const description = pageData.description || (isEn ? enDescription : zhDescription)
    const image = isEn ? `${siteUrl}/og-image.png` : `${siteUrl}/og-image-zh.png`
    const imageAlt = isEn
      ? 'iphone-control: Let AI agents operate real iPhones and iPads over USB or Wi-Fi'
      : 'iphone-control：让 AI agent 通过 USB 或 Wi-Fi 操作真实的 iPhone 与 iPad'

    const isBlogArticle = baseRel.startsWith('blog/') && baseRel !== 'blog/'
    const heads: HeadConfig[] = [
      ['link', { rel: 'canonical', href: canonical }],
      ['link', { rel: 'alternate', hreflang: 'zh-CN', href: zhUrl }],
      ['link', { rel: 'alternate', hreflang: 'en', href: enUrl }],
      ['link', { rel: 'alternate', hreflang: 'x-default', href: enUrl }],
      ['meta', { property: 'og:type', content: isBlogArticle ? 'article' : 'website' }],
      ['meta', { property: 'og:site_name', content: 'iphone-control' }],
      ['meta', { property: 'og:locale', content: isEn ? 'en_US' : 'zh_CN' }],
      ['meta', { property: 'og:locale:alternate', content: isEn ? 'zh_CN' : 'en_US' }],
      ['meta', { property: 'og:title', content: title }],
      ['meta', { property: 'og:description', content: description }],
      ['meta', { property: 'og:url', content: canonical }],
      ['meta', { property: 'og:image', content: image }],
      ['meta', { property: 'og:image:width', content: '1280' }],
      ['meta', { property: 'og:image:height', content: '640' }],
      ['meta', { property: 'og:image:alt', content: imageAlt }],
      ['meta', { name: 'twitter:card', content: 'summary_large_image' }],
      ['meta', { name: 'twitter:title', content: title }],
      ['meta', { name: 'twitter:description', content: description }],
      ['meta', { name: 'twitter:image', content: image }],
    ]

    if (pageData.relativePath === 'index.md' || pageData.relativePath === 'en/index.md') {
      const jsonLd = {
        '@context': 'https://schema.org',
        '@type': 'SoftwareApplication',
        name: 'iphone-control',
        applicationCategory: 'DeveloperApplication',
        operatingSystem: 'Linux, macOS',
        softwareVersion: appVersion,
        license: 'https://opensource.org/licenses/MIT',
        url: canonical,
        codeRepository: repo,
        downloadUrl: `${repo}/releases/latest`,
        image,
        description,
        inLanguage: isEn ? 'en' : 'zh-CN',
        isAccessibleForFree: true,
        offers: {
          '@type': 'Offer',
          price: '0',
          priceCurrency: 'USD',
        },
      }
      heads.push(['script', { type: 'application/ld+json' }, JSON.stringify(jsonLd)])
    }

    return heads
  },

  locales: {
    root: {
      label: '简体中文',
      lang: 'zh-CN',
      themeConfig: {
        nav: [
          { text: '首页', link: '/' },
          { text: '指南', link: '/guide/what-is-iphone-control' },
          { text: '场景与对比', link: '/guide/use-cases' },
          { text: '工程博客', link: '/blog/' },
          { text: '更新日志', link: `${repo}/blob/main/CHANGELOG.zh-CN.md` },
        ],
        sidebar: [
          {
            text: '指南',
            items: [
              { text: '什么是 iphone-control？', link: '/guide/what-is-iphone-control' },
              { text: '使用场景与方案对比', link: '/guide/use-cases' },
              { text: '快速开始', link: '/guide/getting-started' },
              { text: '接入 AI 客户端', link: '/guide/mcp-clients' },
              { text: '工具一览', link: '/guide/tools' },
            ],
          },
          {
            text: '使用',
            items: [
              { text: '控制台与远程使用', link: '/guide/remote' },
              { text: '配置', link: '/guide/configuration' },
              { text: '命令行', link: '/guide/cli' },
              { text: '多台设备', link: '/guide/multi-device' },
              { text: '同时控制多台（多实例）', link: '/guide/instances' },
              { text: '通知', link: '/guide/notifications' },
              { text: '自动解锁', link: '/guide/auto-unlock' },
              { text: '安全与隐私', link: '/guide/security' },
            ],
          },
          {
            text: '安装部署',
            items: [
              { text: '从源码编译', link: '/deploy/source' },
              { text: 'macOS', link: '/deploy/macos' },
              { text: 'Windows（实验性）', link: '/deploy/windows' },
              { text: '数据与备份', link: '/deploy/backup' },
            ],
          },
          {
            text: '故障排除',
            items: [{ text: '常见问题', link: '/troubleshoot/faq' }],
          },
          {
            text: '工程博客',
            items: [
              { text: '全部文章', link: '/blog/' },
              { text: 'Wi-Fi 50 ms 延迟与 TCP_QUICKACK', link: '/blog/linux-wifi-tcp-quickack' },
            ],
          },
          {
            text: '参与开发',
            items: [
              { text: '贡献指南', link: `${repo}/blob/main/CONTRIBUTING.md` },
              { text: '架构与设计', link: `${repo}/tree/main/docs` },
            ],
          },
        ],
        editLink: { pattern: `${repo}/edit/main/website/:path`, text: '在 GitHub 上编辑此页' },
        lastUpdated: { text: '最后更新' },
        docFooter: { prev: '上一页', next: '下一页' },
        outline: { label: '本页目录' },
        returnToTopLabel: '回到顶部',
        sidebarMenuLabel: '菜单',
        darkModeSwitchLabel: '外观',
        footer: {
          message: '基于 MIT 协议开源 · 与 Apple Inc. 无关',
          copyright: 'Copyright © 2026-present iphone-control contributors',
        },
      },
    },
    en: {
      label: 'English',
      lang: 'en-US',
      description: enDescription,
      themeConfig: {
        nav: [
          { text: 'Home', link: '/en/' },
          { text: 'Guide', link: '/en/guide/what-is-iphone-control' },
          { text: 'Use Cases', link: '/en/guide/use-cases' },
          { text: 'Blog', link: '/en/blog/' },
          { text: 'Changelog', link: `${repo}/blob/main/CHANGELOG.md` },
        ],
        sidebar: [
          {
            text: 'Guide',
            items: [
              { text: 'What is iphone-control?', link: '/en/guide/what-is-iphone-control' },
              { text: 'Use Cases & Comparison', link: '/en/guide/use-cases' },
              { text: 'Getting Started', link: '/en/guide/getting-started' },
              { text: 'Connect an AI Client', link: '/en/guide/mcp-clients' },
              { text: 'Tools', link: '/en/guide/tools' },
            ],
          },
          {
            text: 'Usage',
            items: [
              { text: 'Viewer and Remote Use', link: '/en/guide/remote' },
              { text: 'Configuration', link: '/en/guide/configuration' },
              { text: 'CLI', link: '/en/guide/cli' },
              { text: 'Several Devices', link: '/en/guide/multi-device' },
              { text: 'Several Devices at Once', link: '/en/guide/instances' },
              { text: 'Notifications', link: '/en/guide/notifications' },
              { text: 'Auto-unlock', link: '/en/guide/auto-unlock' },
              { text: 'Security and Privacy', link: '/en/guide/security' },
            ],
          },
          {
            text: 'Deployment',
            items: [
              { text: 'Build from Source', link: '/en/deploy/source' },
              { text: 'macOS', link: '/en/deploy/macos' },
              { text: 'Windows (experimental)', link: '/en/deploy/windows' },
              { text: 'Data and Backups', link: '/en/deploy/backup' },
            ],
          },
          {
            text: 'Troubleshooting',
            items: [{ text: 'FAQ', link: '/en/troubleshoot/faq' }],
          },
          {
            text: 'Engineering Blog',
            items: [
              { text: 'All Posts', link: '/en/blog/' },
              { text: 'Wi-Fi 50 ms Stall & TCP_QUICKACK', link: '/en/blog/linux-wifi-tcp-quickack' },
            ],
          },
          {
            text: 'Development',
            items: [
              { text: 'Contributing', link: `${repo}/blob/main/CONTRIBUTING.md` },
              { text: 'Architecture and Design', link: `${repo}/tree/main/docs` },
            ],
          },
        ],
        editLink: { pattern: `${repo}/edit/main/website/:path`, text: 'Edit this page on GitHub' },
        footer: {
          message: 'Released under the MIT License · Not affiliated with Apple Inc.',
          copyright: 'Copyright © 2026-present iphone-control contributors',
        },
      },
    },
  },

  themeConfig: {
    logo: { src: '/logo.svg', width: 24, height: 24 },
    socialLinks: [{ icon: 'github', link: repo }],
    search: {
      provider: 'local',
      options: {
        locales: {
          root: {
            translations: {
              button: { buttonText: '搜索', buttonAriaLabel: '搜索' },
              modal: {
                displayDetails: '显示详情',
                resetButtonTitle: '清除',
                backButtonTitle: '关闭搜索',
                noResultsText: '没有找到结果',
                footer: { selectText: '选择', navigateText: '切换', closeText: '关闭' },
              },
            },
          },
        },
      },
    },
  },
})
