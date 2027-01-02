// The chronicle's articles, newest first: the list on /articles/ and the
// picture at the top of each article. To add an article, add a line here. Its
// title and description come from its own page.
//
// `date` is when the thing happened; the article says when it was published.
export interface Article {
  slug: string;
  date: string;
  blurb: string;
  icon: string;
  tone: 'emerald' | 'gold' | 'copper';
}

export const FEATURED = 'four-bugs-from-a-model-checker';

export const articles: Article[] = [
  { slug: 'ci-server-restart', date: '1 Jan 2027', icon: 'terminal', tone: 'gold', blurb: 'Our README says two other tools lose builds when they restart. We go and read the issues it links to.' },
  { slug: 'model-checking-a-race', date: '25 Dec 2026', icon: 'workflow', tone: 'emerald', blurb: 'The model has passed for three weeks. We split one of its moves in two and find what it was hiding.' },
  { slug: 'four-bugs-from-a-model-checker', date: '1 Dec 2026', icon: 'bug', tone: 'copper', blurb: 'Reviewers find five bugs in the same corner. We write a model of it, to see if a program would have found them.' },
  { slug: 'half-delivered-webhooks', date: '22 Nov 2026', icon: 'network', tone: 'emerald', blurb: 'A webhook is marked as done before it is, and pressing Redeliver does nothing.' },
  { slug: 'the-leader-that-came-back', date: '1 Nov 2026', icon: 'timer', tone: 'gold', blurb: 'A leader is paused, replaced, and wakes up with a write still in its hand. The fix takes three tries.' },
  { slug: 'deleting-the-deployment-tracker', date: '28 Oct 2026', icon: 'rocket', tone: 'copper', blurb: 'The deployments board is six days old, tested and merged. It is also turning us into a different product.' },
  { slug: 'the-cache-rule', date: '3 Aug 2026', icon: 'container', tone: 'gold', blurb: 'We write one rule in place of a replication protocol, and find our own code breaking it.' },
  { slug: 'sharing-files-between-pods', date: 'Jul–Aug 2026', icon: 'package', tone: 'emerald', blurb: 'We measure, guess wrong about which half is slow, and build 10,000 lines to speed up the fast half.' },
];

/** Not a chapter: it is in the page's Related list. */
export const guide: Article = { slug: 'forgejo-ci-on-kubernetes', date: 'Guide', icon: 'git-branch', tone: 'emerald', blurb: 'Four ways to do it, and what each asks of your cluster.' };

/** The article a docs entry id (`articles/<slug>`) names, if it is one. */
export const chapter = (id: string): Article | undefined =>
  [...articles, guide].find((a) => id === `articles/${a.slug}`);

/** The chapter that happened after this one; none after the last or the guide. */
export const nextChapter = (article: Article): Article | undefined =>
  articles[articles.indexOf(article) - 1];
