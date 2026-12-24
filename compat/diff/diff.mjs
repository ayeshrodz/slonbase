// Differential test: the same requests to PocketBase and slonbase, compared as JSON (values
// that differ by nature, such as times, tokens and generated ids, are compared by type).
//
//   node diff.mjs <pocketbase url> <slonbase url> [--seed] [--fuzz N] [--only substring] [-v]
//
// --seed creates the same collections and records (fixed ids) on both; --fuzz N adds N random
// HTML documents (FUZZ_SEED picks the sequence) whose excerpts are compared at 8 settings.
// Both servers need the superuser COMPAT_EMAIL / COMPAT_PASSWORD, and batch requests enabled.
// See run.sh, which starts both and runs this.
const [pbURL, sbURL, ...flags] = process.argv.slice(2);
const seed = flags.includes("--seed");
const only = flags.includes("--only") ? flags[flags.indexOf("--only") + 1] : null;
const verbose = flags.includes("-v");
const EMAIL = process.env.COMPAT_EMAIL || "admin@example.com";
const PASSWORD = process.env.COMPAT_PASSWORD || "admin-password-1";
const fuzzCount = flags.includes("--fuzz") ? Number(flags[flags.indexOf("--fuzz") + 1]) : 0;

// random HTML from a seeded generator: tags (every excluded and inline one, blocks, tables,
// foreign content), entities, comments, unclosed and misnested tags, Unicode and whitespace
function rng(seed) {
  let x = seed >>> 0 || 1;
  return () => ((x ^= x << 13), (x ^= x >>> 17), (x ^= x << 5), (x >>> 0) / 4294967296);
}
const TAGS = ["p", "div", "span", "b", "i", "em", "strong", "a", "code", "br", "ul", "li", "ol", "h1", "h2",
  "table", "tr", "td", "th", "tbody", "blockquote", "pre", "img", "svg", "math", "button", "form", "input",
  "textarea", "select", "option", "script", "style", "template", "iframe", "noscript", "head", "title",
  "label", "small", "sub", "sup", "time", "q", "cite", "abbr", "dialog", "picture", "object", "embed",
  "section", "article", "header", "footer", "hr", "body", "html", "frameset", "caption", "colgroup", "col",
  "dl", "dt", "dd", "figure", "figcaption", "mark", "del", "ins", "s", "u", "font", "center", "marquee"];
const TEXTS = ["hello", "world", "  spaced   out  ", "\t\ttab", "\nnew\nline", "\r\ncrlf", "&amp;", "&lt;", "&gt;",
  "&nbsp;", "&#160;", "&copy;", "&unknown;", "&#x1F600;", "Привет", "日本語", "🎉", "x", "long text that goes on and on",
  "\f", "a&b", "<", ">", "\u00a0", "\u2003em", "word", "123", "ünïcödé", "\u200bzero"];
function randomHTML(r) {
  const pick = (a) => a[Math.floor(r() * a.length)];
  let out = "";
  const n = 1 + Math.floor(r() * 25);
  const open = [];
  for (let i = 0; i < n; i++) {
    const k = r();
    if (k < 0.35) out += pick(TEXTS);
    else if (k < 0.65) { const t = pick(TAGS); out += `<${t}${r() < 0.2 ? ' class="c"' : ""}>`; open.push(t); }
    else if (k < 0.85 && open.length) { out += `</${open.pop()}>`; }
    else if (k < 0.9) out += "<!-- c -->";
    else if (k < 0.95) out += `</${pick(TAGS)}>`;
    else out += " ";
  }
  if (r() < 0.5) while (open.length) out += `</${open.pop()}>`;
  return out;
}


async function login(url) {
  const res = await fetch(url + "/api/collections/_superusers/auth-with-password", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ identity: EMAIL, password: PASSWORD }),
  });
  if (!res.ok) throw new Error(`${url} login: ${res.status} ${await res.text()}`);
  return (await res.json()).token;
}

async function call(url, token, method, path, body) {
  const res = await fetch(url + path, {
    method,
    headers: { "content-type": "application/json", ...(token ? { authorization: token } : {}) },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  let json;
  try {
    json = JSON.parse(text);
  } catch {
    json = text;
  }
  return { status: res.status, json };
}

// the HTML corpus for excerpts: real editor output and the parser's corner cases
export const HTML = [
  "<p>Hello <b>world</b>!</p><p>Second   paragraph</p>",
  "<h1>Title</h1><p>Body with <a href='#'>a link</a> and <code>code</code>.</p>",
  "plain text without tags",
  "  leading and trailing   spaces  ",
  "<p>a<p>b<p>c",
  "<div><p>nested <span>inline <em>deep</em></span></p><ul><li>one</li><li>two</li></ul></div>",
  "<p>entities: &amp; &lt;tag&gt; &quot;q&quot; &#39;s&#39; &copy; &nbsp;x&nbsp;&nbsp;y</p>",
  "<style>p{color:red}</style><script>alert(1)</script><p>visible</p>",
  "<p>before<img src=x alt=image>after</p><svg><text>svg text</text></svg><p>end</p>",
  "<button>btn</button><form><input value=v><textarea>ta</textarea></form><select><option>o</option></select>ok",
  "<template><p>hidden</p></template><dialog>d</dialog><iframe>if</iframe>shown",
  "<table><tr><td>cell1</td><td>cell2</td></tr></table>",
  "<table>foster<tr><td>x</td></tr></table>",
  "<p>line<br>break<br/>again</p>",
  "<!-- a comment --><p>after comment</p>",
  "<title>head title</title><p>body</p>",
  "<p>Привет, мир! Это длинный текст на русском языке для проверки обрезки.</p>",
  "<p>日本語のテキストです。これは長い文章で、切り詰めのテストに使います。</p>",
  "<p>emoji 🎉🎉🎉 party 🥳 time</p>",
  "<p>tabs\tand\nnewlines\r\nand\fform feeds</p>",
  "<noscript>no script text</noscript><p>after</p>",
  "<p>unclosed <b>bold <i>italic</p> after",
  "<pre>  pre   formatted\n  text  </pre>",
  "<p>a</p>\n\n<p>b</p>",
  "<blockquote>quote</blockquote><hr><p>after hr</p>",
  "<p>" + "word ".repeat(60) + "</p>",
  "<p><b>" + "x".repeat(120) + "</b></p>",
  "<p>short</p>",
  "",
  "<p></p><p> </p>",
  "<span>in</span><span>line</span><div>block</div><span>again</span>",
  "<p>&amp;amp; &unknown; &#x1F600; &#128512;</p>",
  "<math><mi>x</mi></math> math",
  "<p>x</p>" + "<p>y</p>".repeat(30),
];

const IDS = {
  author1: "author000000001",
  author2: "author000000002",
  member1: "member000000001",
  member2: "member000000002",
};
const MEMBER_PASSWORD = "member-password-1";

// a member's token on a server (after seeding)
async function memberLogin(url) {
  const r = await call(url, null, "POST", "/api/collections/members/auth-with-password", {
    identity: "m1@example.com", password: MEMBER_PASSWORD,
  });
  if (r.status !== 200) throw new Error(`${url} member login: ${JSON.stringify(r.json)}`);
  return r.json.token;
}
const postId = (i) => "post" + String(i).padStart(11, "0");

async function seedFuzz(url) {
  const token = await login(url);
  await call(url, token, "DELETE", "/api/collections/fuzz");
  let r = await call(url, token, "POST", "/api/collections", {
    name: "fuzz", type: "base", listRule: "", viewRule: "", fields: [{ name: "html", type: "editor" }],
  });
  if (r.status !== 200) throw new Error(`${url} fuzz: ${JSON.stringify(r.json)}`);
  const rand = rng(Number(process.env.FUZZ_SEED || 12345));
  const requests = [];
  for (let i = 0; i < fuzzCount; i++) {
    requests.push({ method: "POST", url: "/api/collections/fuzz/records",
      body: { id: "fuzz" + String(i).padStart(11, "0"), html: randomHTML(rand) } });
  }
  for (let i = 0; i < requests.length; i += 50) {
    r = await call(url, token, "POST", "/api/batch", { requests: requests.slice(i, i + 50) });
    if (r.status !== 200) throw new Error(`${url} fuzz batch: ${JSON.stringify(r.json).slice(0, 300)}`);
  }
}

const DEEP = {
  ok510: "<div>".repeat(510) + "x",
  div511: "<div>".repeat(511) + "x",
  bold600: "<b>".repeat(600) + "x",
  table300: "<table><tr><td>".repeat(300) + "x",
  p2000: "<p>a".repeat(2000),
  closed: "<div>".repeat(600) + "x" + "</div>".repeat(600),
  fine: "<p>fine</p>",
};

async function seedDeep(url) {
  const token = await login(url);
  await call(url, token, "DELETE", "/api/collections/deepdocs");
  const r = await call(url, token, "POST", "/api/collections", {
    name: "deepdocs", type: "base", listRule: "", viewRule: "",
    fields: [{ name: "name", type: "text" }, { name: "html", type: "editor" }],
  });
  if (r.status !== 200) throw new Error(`${url} deepdocs: ${JSON.stringify(r.json)}`);
  for (const [i, [name, html]] of Object.entries(DEEP).entries()) {
    const c = await call(url, token, "POST", "/api/collections/deepdocs/records", { id: "deep" + String(i).padStart(11, "0"), name, html });
    if (c.status !== 200) throw new Error(`${url} deep ${name}: ${JSON.stringify(c.json)}`);
  }
}

async function seedServer(url) {
  await seedDeep(url);
  const token = await login(url);
  for (const name of ["posts", "authors"]) {
    await call(url, token, "DELETE", `/api/collections/${name}`);
  }
  let r = await call(url, token, "POST", "/api/collections", {
    name: "authors",
    type: "base",
    listRule: "",
    viewRule: "",
    fields: [
      { name: "name", type: "text" },
      { name: "bio", type: "editor" },
    ],
  });
  if (r.status !== 200) throw new Error(`${url} authors: ${JSON.stringify(r.json)}`);
  const authors = r.json;
  r = await call(url, token, "POST", "/api/collections", {
    name: "posts",
    type: "base",
    listRule: "",
    viewRule: "",
    fields: [
      { name: "title", type: "text" },
      { name: "body", type: "editor" },
      { name: "summary", type: "text" },
      { name: "views", type: "number" },
      { name: "tags", type: "select", values: ["a", "b", "c"], maxSelect: 3 },
      { name: "author", type: "relation", collectionId: authors.id, maxSelect: 1 },
      { name: "meta", type: "json" },
    ],
  });
  if (r.status !== 200) throw new Error(`${url} posts: ${JSON.stringify(r.json)}`);
  r = await call(url, token, "POST", "/api/collections", {
    name: "members",
    type: "auth",
    createRule: "",
    listRule: "id = @request.auth.id",
    viewRule: "id = @request.auth.id",
    updateRule: "id = @request.auth.id",
    fields: [{ name: "name", type: "text", max: 40 }],
  });
  if (r.status !== 200) throw new Error(`${url} members: ${JSON.stringify(r.json)}`);
  for (const [i, id] of [IDS.member1, IDS.member2].entries()) {
    r = await call(url, token, "POST", "/api/collections/members/records", {
      id, email: `m${i + 1}@example.com`, password: MEMBER_PASSWORD, passwordConfirm: MEMBER_PASSWORD,
      name: `Member ${i + 1}`, emailVisibility: i === 0,
    });
    if (r.status !== 200) throw new Error(`${url} member: ${JSON.stringify(r.json)}`);
  }
  for (const [i, id] of [IDS.author1, IDS.author2].entries()) {
    r = await call(url, token, "POST", "/api/collections/authors/records", {
      id,
      name: `Author ${i + 1}`,
      bio: `<p>Bio of <b>author ${i + 1}</b>, who writes a lot about many things.</p>`,
    });
    if (r.status !== 200) throw new Error(`${url} author: ${JSON.stringify(r.json)}`);
  }
  for (const [i, html] of HTML.entries()) {
    r = await call(url, token, "POST", "/api/collections/posts/records", {
      id: postId(i),
      title: `Post ${i}`,
      body: html,
      summary: html,
      views: i,
      tags: ["a", "b"].slice(0, i % 3),
      author: i % 2 ? IDS.author1 : IDS.author2,
      meta: { n: i, nested: { deep: "x", list: [{ k: 1, v: 2 }] } },
    });
    if (r.status !== 200) throw new Error(`${url} post ${i}: ${JSON.stringify(r.json)}`);
  }
}

// a dry-run view's answer, as it can be compared
function viewShape(json) {
  if (!json || !Array.isArray(json.fields)) return json;
  return {
    // everything but the ids (random on both sides) and other collections' ids
    fields: json.fields.map(({ id, ...f }) => ("collectionId" in f ? { ...f, collectionId: typeof f.collectionId } : f)),
    sample: (json.sample || []).map((r) => ({ ...r, collectionName: typeof r.collectionName, collectionId: typeof r.collectionId })),
  };
}

// the requests: [name, method, path, body?, auth?, shape?]
function cases() {
  const out = [];
  const one = postId(0);
  const sort = "&sort=id&perPage=100";
  const list = (q) => `/api/collections/posts/records?${q}${sort}`;
  out.push(["plain pick", "GET", list("fields=id,title")]);
  out.push(["star", "GET", list("fields=*")]);
  out.push(["star and expand pick", "GET", list("expand=author&fields=*,expand.author.name")]);
  out.push(["only expand name", "GET", list("expand=author&fields=id,expand.author.name")]);
  out.push(["expand whole", "GET", list("expand=author&fields=id,expand")]);
  out.push(["expand nested star", "GET", list("expand=author&fields=id,expand.author.*")]);
  out.push(["json nested", "GET", list("fields=id,meta.nested.deep")]);
  out.push(["json array of maps", "GET", list("fields=id,meta.nested.list.k")]);
  out.push(["unknown field", "GET", list("fields=id,nope")]);
  out.push(["spaces", "GET", list("fields= id , title ")]);
  out.push(["view one", "GET", `/api/collections/posts/records/${one}?fields=id,title`]);
  out.push(["view expand", "GET", `/api/collections/posts/records/${one}?expand=author&fields=id,expand.author.bio:excerpt(10)`]);
  out.push(["list envelope keys", "GET", list("fields=page")]);
  for (const max of [1, 5, 10, 20, 50, 100, 200]) {
    out.push([`excerpt ${max}`, "GET", list(`fields=id,body:excerpt(${max})`)]);
    out.push([`excerpt ${max} ellipsis`, "GET", list(`fields=id,body:excerpt(${max},true)`)]);
  }
  out.push(["excerpt on text field", "GET", list("fields=id,summary:excerpt(30,true)")]);
  out.push(["excerpt on number", "GET", list("fields=id,views:excerpt(3)")]);
  out.push(["excerpt on array", "GET", list("fields=id,tags:excerpt(3)")]);
  out.push(["excerpt with star", "GET", list("fields=*,body:excerpt(15,1)")]);
  out.push(["excerpt spaces in args", "GET", list("fields=id,body:excerpt( 12 , true )")]);
  out.push(["excerpt ellipsis false", "GET", list("fields=id,body:excerpt(12,false)")]);
  out.push(["excerpt ellipsis t", "GET", list("fields=id,body:excerpt(12,t)")]);
  out.push(["excerpt ellipsis junk", "GET", list("fields=id,body:excerpt(12,junk)")]);
  out.push(["excerpt float max", "GET", list("fields=id,body:excerpt(12.7)")]);
  out.push(["excerpt zero", "GET", list("fields=id,body:excerpt(0)")]);
  out.push(["excerpt negative", "GET", list("fields=id,body:excerpt(-3)")]);
  out.push(["excerpt no args", "GET", list("fields=id,body:excerpt()")]);
  out.push(["excerpt too many args", "GET", list("fields=id,body:excerpt(1,2,3)")]);
  out.push(["unknown modifier", "GET", list("fields=id,body:nope(1)")]);
  out.push(["excerpt bare", "GET", list("fields=id,body:excerpt")]);
  out.push(["auth fields", "POST", "/api/collections/_superusers/auth-with-password?fields=record.email", { identity: EMAIL, password: PASSWORD }, false]);
  out.push(["auth fields token", "POST", "/api/collections/_superusers/auth-with-password?fields=token,record.collectionName", { identity: EMAIL, password: PASSWORD }, false]);
  out.push(["error response not picked", "GET", "/api/collections/posts/records/missing000000000?fields=id"]);
  out.push(["health fields", "GET", "/api/health?fields=message"]);
  out.push(["create picked", "POST", "/api/collections/posts/records?fields=title,body:excerpt(4,true)", { id: "newpost00000001", title: "new", body: "<p>Fresh post body</p>" }]);
  out.push(["update picked", "PATCH", `/api/collections/posts/records/${postId(3)}?fields=id,views`, { views: 99 }]);
  out.push(["expand excerpt", "GET", list("expand=author&fields=id,expand.author.bio:excerpt(12,true)")]);
  out.push(["star modifier", "GET", list("fields=*:excerpt(4)")]);
  out.push(["duplicate names", "GET", list("fields=title,title:excerpt(3)")]);
  out.push(["duplicate names reversed", "GET", list("fields=title:excerpt(3),title")]);
  out.push(["trailing dot", "GET", list("expand=author&fields=id,expand.")]);
  out.push(["double dot", "GET", list("expand=author&fields=id,expand..author")]);
  out.push(["settings fields", "GET", "/api/settings?fields=meta.hideControls,batch"]);
  out.push(["collection view fields", "GET", "/api/collections/posts?fields=name,fields.name"]);
  out.push(["batch sub fields", "POST", "/api/batch", { requests: [
    { method: "PATCH", url: `/api/collections/posts/records/${postId(5)}?fields=id,body:excerpt(6,true)`, body: { views: 5 } },
    { method: "PATCH", url: `/api/collections/posts/records/${postId(6)}`, body: { views: 6 } },
  ] }]);
  out.push(["batch top fields", "POST", "/api/batch?fields=status", { requests: [
    { method: "PATCH", url: `/api/collections/posts/records/${postId(7)}`, body: { views: 7 } },
  ] }]);
  for (const name of Object.keys(DEEP)) {
    out.push([`deep ${name}`, "GET", `/api/collections/deepdocs/records?filter=name='${name}'&fields=name,html:excerpt(20)`]);
  }
  out.push(["deep list (one fails: all unpicked)", "GET", "/api/collections/deepdocs/records?sort=id&fields=name,html:excerpt(20)"]);
  out.push(["deep view", "GET", "/api/collections/deepdocs/records/deep00000000001?fields=name,html:excerpt(20)"]);
  out.push(["deep without modifier", "GET", "/api/collections/deepdocs/records?sort=id&fields=name"]);
  if (fuzzCount) {
    for (const m of ["1", "3", "10", "25", "80", "400", "3,true", "25,true"]) {
      for (let page = 1; page <= Math.ceil(fuzzCount / 500); page++) {
        out.push([`fuzz excerpt(${m}) page ${page}`, "GET",
          `/api/collections/fuzz/records?sort=id&perPage=500&page=${page}&fields=id,html:excerpt(${m})`]);
      }
    }
  }
  // fields are compared by name and type: PocketBase copies a column's source field (with
  // its id and options) where slonbase infers each from the column's PostgreSQL type
  const dry = (query) => ["POST", "/api/collections/meta/dry-run-view", { query }, true, viewShape];
  out.push(["dry-run view", ...dry("SELECT id, title, views, published, meta FROM posts ORDER BY id")]);
  out.push(["dry-run view joined", ...dry("SELECT p.id, p.title, a.name AS author_name FROM posts p JOIN authors a ON a.id = p.author ORDER BY p.id")]);
  // columns taken from collection fields are copies of them (a collection's id, a relation)
  out.push(["dry-run view copied fields", ...dry("SELECT p.id, p.title AS headline, p.tags, p.author, p.views, a.id AS writer, a.bio FROM posts p JOIN authors a ON a.id = p.author ORDER BY p.id")]);
  out.push(["dry-run view fields picked", "POST", "/api/collections/meta/dry-run-view?fields=sample.id,fields.name", { query: "SELECT id, title FROM posts ORDER BY id" }]);
  out.push(["dry-run view no id", ...dry("SELECT title FROM posts")]);
  out.push(["dry-run view duplicate ids", ...dry("SELECT author AS id FROM posts")]);
  out.push(["dry-run view not a select", ...dry("DELETE FROM posts")]);
  out.push(["dry-run view blank", ...dry("")]);
  out.push(["dry-run view bad sql", ...dry("SELECT id FROM nope")]);
  out.push(["dry-run view guest", "POST", "/api/collections/meta/dry-run-view", { query: "SELECT id FROM posts" }, false]);
  // auth flows: sign-up, sign-in, refresh, rules, emails
  const pw = MEMBER_PASSWORD;
  out.push(["sign up", "POST", "/api/collections/members/records",
    { id: "member000000009", email: "new@example.com", password: pw, passwordConfirm: pw, name: "New" }, false]);
  out.push(["sign up mismatch", "POST", "/api/collections/members/records",
    { email: "x@example.com", password: pw, passwordConfirm: pw + "x" }, false]);
  out.push(["sign up short password", "POST", "/api/collections/members/records",
    { email: "y@example.com", password: "short", passwordConfirm: "short" }, false]);
  out.push(["sign up taken email", "POST", "/api/collections/members/records",
    { email: "m2@example.com", password: pw, passwordConfirm: pw }, false]);
  out.push(["sign up bad email", "POST", "/api/collections/members/records",
    { email: "not-an-email", password: pw, passwordConfirm: pw }, false]);
  out.push(["sign up too long name", "POST", "/api/collections/members/records",
    { email: "z@example.com", password: pw, passwordConfirm: pw, name: "n".repeat(41) }, false]);
  out.push(["sign in", "POST", "/api/collections/members/auth-with-password", { identity: "m1@example.com", password: pw }, false]);
  out.push(["sign in wrong password", "POST", "/api/collections/members/auth-with-password", { identity: "m1@example.com", password: "wrong" }, false]);
  out.push(["sign in unknown", "POST", "/api/collections/members/auth-with-password", { identity: "nobody@example.com", password: pw }, false]);
  out.push(["sign in blank", "POST", "/api/collections/members/auth-with-password", {}, false]);
  out.push(["auth methods", "GET", "/api/collections/members/auth-methods", undefined, false]);
  out.push(["auth refresh", "POST", "/api/collections/members/auth-refresh", undefined, "member"]);
  out.push(["auth refresh guest", "POST", "/api/collections/members/auth-refresh", undefined, false]);
  out.push(["members as a member", "GET", "/api/collections/members/records?sort=id", undefined, "member"]);
  out.push(["members as a guest", "GET", "/api/collections/members/records?sort=id", undefined, false]);
  out.push(["members as a superuser", "GET", "/api/collections/members/records?sort=id"]);
  out.push(["other member", "GET", `/api/collections/members/records/${IDS.member2}`, undefined, "member"]);
  out.push(["own member", "GET", `/api/collections/members/records/${IDS.member1}`, undefined, "member"]);
  out.push(["update other member", "PATCH", `/api/collections/members/records/${IDS.member2}`, { name: "x" }, "member"]);
  out.push(["update own member", "PATCH", `/api/collections/members/records/${IDS.member1}`, { name: "Renamed" }, "member"]);
  out.push(["change email without the password", "PATCH", `/api/collections/members/records/${IDS.member1}`, { email: "other@example.com" }, "member"]);
  out.push(["change password without the old one", "PATCH", `/api/collections/members/records/${IDS.member1}`, { password: pw + "2", passwordConfirm: pw + "2" }, "member"]);
  out.push(["password reset request", "POST", "/api/collections/members/request-password-reset", { email: "nobody@example.com" }, false]);
  out.push(["password reset bad token", "POST", "/api/collections/members/confirm-password-reset", { token: "x", password: pw, passwordConfirm: pw }, false]);
  out.push(["verification request", "POST", "/api/collections/members/request-verification", { email: "nobody@example.com" }, false]);
  // batch requests: all or nothing
  out.push(["batch create update delete", "POST", "/api/batch", { requests: [
    { method: "POST", url: "/api/collections/posts/records", body: { id: "batchpost000001", title: "b1", views: 1 } },
    { method: "PATCH", url: "/api/collections/posts/records/batchpost000001", body: { "views+": 2, "tags+": ["c"] } },
    { method: "PUT", url: "/api/collections/posts/records", body: { id: "batchpost000002", title: "upserted" } },
    { method: "DELETE", url: `/api/collections/posts/records/${postId(9)}` },
  ] }]);
  out.push(["batch one fails", "POST", "/api/batch", { requests: [
    { method: "POST", url: "/api/collections/posts/records", body: { id: "batchpost000003", title: "kept?" } },
    { method: "PATCH", url: "/api/collections/posts/records/missing000000000", body: { title: "x" } },
  ] }]);
  out.push(["batch rolled back", "GET", "/api/collections/posts/records/batchpost000003"]);
  out.push(["batch bad request", "POST", "/api/batch", { requests: [{ method: "GET", url: "/api/collections/posts/records" }] }]);
  out.push(["batch empty", "POST", "/api/batch", { requests: [] }]);
  // (a number field given "x": PocketBase stores 0, slonbase refuses it; see the migration guide)
  out.push(["validation codes", "POST", "/api/collections/posts/records", { title: 5, tags: ["nope"], author: "missing000000000" }]);
  out.push(["collections list fields", "GET", "/api/collections?fields=name&sort=name&filter=" + encodeURIComponent("name~'posts'")]);
  return out;
}

// What rules and filters make of values that aren't there, of empty ones and of lists, over
// records with nothing set (e), with values (a, and b with two items in its lists) and with
// nothing set but an empty related record (c). Each row says which records it matches.
const PW = "password-0123";
const relId = (n) => "rvrel000000000" + n;

async function seedRules(url) {
  const token = await login(url);
  const must = async (path, body) => {
    const r = await call(url, token, "POST", path, body);
    if (r.status !== 200) throw new Error(`${url} ${path}: ${JSON.stringify(r.json)}`);
    return r.json;
  };
  for (const name of ["rvview", "rvitems", "rvusers", "rvnone", "rvblank", "rvnobody", "rvplaces", "rvrel"]) {
    await call(url, token, "DELETE", `/api/collections/${name}`);
  }
  const rel = await must("/api/collections", {
    name: "rvrel", type: "base", listRule: "", viewRule: "",
    fields: [{ name: "name", type: "text" }, { name: "num", type: "number" }, { name: "flag", type: "bool" },
      { name: "dt", type: "date" }, { name: "tags", type: "select", values: ["a", "b", "c"], maxSelect: 3 }],
  });
  const relation = (name, maxSelect) => ({ name, type: "relation", collectionId: rel.id, maxSelect });
  await must("/api/collections", {
    name: "rvusers", type: "auth",
    fields: [{ name: "role", type: "text" }, { name: "lvl", type: "number" }, { name: "since", type: "date" },
      relation("team", 1), relation("teams", 5)],
  });
  await must("/api/collections", {
    name: "rvitems", type: "base", listRule: "", viewRule: "", createRule: "",
    fields: [{ name: "t", type: "text" }, { name: "n", type: "number" }, { name: "b", type: "bool" },
      { name: "d", type: "date" }, { name: "sm", type: "select", values: ["a", "b", "c"], maxSelect: 3 },
      relation("r", 1), relation("rm", 5), { name: "j", type: "json" }],
  });
  // looked up with @collection: without a record, and with one that has nothing set
  for (const name of ["rvnone", "rvblank"]) {
    await must("/api/collections", {
      name, type: "base",
      fields: [{ name: "t", type: "text" }, { name: "n", type: "number" }, { name: "b", type: "bool" },
        { name: "sm", type: "select", values: ["a", "b", "c"], maxSelect: 3 },
        relation("r", 1), relation("rm", 5)],
    });
  }
  await must("/api/collections", { name: "rvnobody", type: "auth" });
  await must("/api/collections/rvblank/records", {});
  for (const r of [
    { id: relId(1), name: "a", num: 1, flag: true, dt: "2024-01-01 00:00:00.000Z", tags: ["a"] },
    { id: relId(2), name: "b", num: 2, flag: false, dt: "2025-01-01 00:00:00.000Z", tags: ["a", "b"] },
    { id: relId(3) },
  ]) await must("/api/collections/rvrel/records", r);
  for (const [name, values] of [
    ["u1", { role: "a", lvl: 1, since: "2024-01-01 00:00:00.000Z", team: relId(1), teams: [relId(1), relId(2)] }],
    ["u2", { role: "b", lvl: 2, teams: [relId(2)] }],
    ["u3", {}],
  ]) {
    await must("/api/collections/rvusers/records",
      { ...values, email: `${name}@example.com`, password: PW, passwordConfirm: PW });
  }
  for (const [letter, values] of [
    ["e", {}],
    ["a", { t: "a", n: 1, b: true, d: "2024-01-01 00:00:00.000Z", sm: ["a"], r: relId(1), rm: [relId(1)], j: { k: "a" } }],
    ["b", { t: "b", n: 2, b: false, d: "2025-01-01 00:00:00.000Z", sm: ["a", "b"], r: relId(2), rm: [relId(1), relId(2)], j: { k: "b" } }],
    ["c", { r: relId(3), rm: [relId(3)], j: { k: "" } }],
  ]) await must("/api/collections/rvitems/records", { id: "rvitem00000000" + letter, ...values });
  // a view whose columns find nothing for some records: only `a` has a place
  await must("/api/collections", {
    name: "rvplaces", type: "base", fields: [{ name: "name", type: "text" }, { name: "spot", type: "geoPoint" }],
  });
  await must("/api/collections/rvplaces/records", { name: "a", spot: { lon: 1, lat: 2 } });
  await must("/api/collections", {
    name: "rvview", type: "view", listRule: "",
    viewQuery: "SELECT i.id, p.name, p.spot FROM rvitems i LEFT JOIN rvplaces p ON p.name = i.t",
  });
}

const RULE_FIELDS = ["t", "n", "b", "d", "sm", "r", "rm", "r.name", "r.num", "r.flag", "r.dt", "r.tags", "rm.name", "rm.id", "j.k", "j"];

// [filter, records], the same on both servers
function ruleRows() {
  const rows = [];
  // a value that isn't there matches nothing but `=` and `!=`
  for (const op of ["~", "!~", ">", ">=", "<", "<=", "?~", "?!~", "?>", "?>=", "?<", "?<="]) {
    for (const missing of ["null", "@request.query.miss", "@request.body.miss"]) {
      for (const field of RULE_FIELDS) {
        rows.push([`${field} ${op} ${missing}`, "-"], [`${missing} ${op} ${field}`, "-"]);
      }
      rows.push([`${missing} ${op} "zz"`, "-"], [`"zz" ${op} ${missing}`, "-"]);
    }
  }
  const table = `
    t = @request.query.miss|ce ; t != @request.query.miss|ab ; d = ""|ce ; d != ""|ab ; d ~ ""|abce ; d !~ ""|- ; d !~ "2024"|bce
    r.name = ""|ce ; r.name != ""|ab ; r.name !~ ""|- ; r.name !~ "a"|bc ; r.num = ""|e ; r.num != ""|abc ; r.flag = ""|e
    r.flag != ""|abc ; r.dt = ""|ce ; r.dt != ""|ab ; rm.name = ""|ce ; rm.name != ""|ab ; rm.id = ""|e ; rm.id != ""|abc
    n > ""|- ; n >= ""|- ; n < ""|abce ; n <= "abc"|abce ; "" < n|- ; "" > n|abce ; n = ""|- ; b > ""|- ; b <= ""|abce
    r.num > ""|- ; r.num < ""|abc ; j.k = ""|c ; j.k != ""|abe ; j.k !~ "a"|bc ; j !~ "a"|bc
    r.name = t|abce ; r.name != t|- ; d = r.dt|abce ; d = t|ce ; d != t|ab ; j.k = t|abc ; j.k != t|e
    sm ~ "a"|ab ; sm !~ "a"|ce ; sm ?~ "a"|ab ; sm ?!~ "a"|ce ; sm = "[]"|ce ; sm != "[]"|ab ; sm:length = 2|b
    sm:each ~ "a"|a ; rm.name ~ "a"|a ; r.tags ~ "b"|b ; r.tags !~ "b"|ac
    d < "2025-01-01 00:00:00.000Z"|ace ; d <= ""|ce ; d >= ""|abce ; d < ""|- ; d > ""|ab ; d <= @now|abce
    r.dt < "2025-01-01 00:00:00.000Z"|ac ; r.dt <= ""|c ; rm.dt ?< "2025-01-01 00:00:00.000Z"|abc
    rm.dt < "2025-01-01 00:00:00.000Z"|ac ; rm.name ?< @now|c ; rm.name < @now|c ; r.name:lower < @now|c`;
  for (const row of table.trim().split(/\n|;/)) {
    const [filter, records] = row.trim().split("|");
    rows.push([filter, records]);
  }
  return rows;
}

// [filter, records] with `@collection` lookups, the same on both servers: of a collection
// without a record, whose missing values differ from no empty one, and of one record with
// nothing set. `@x` is the lookup's column `x`.
function lookupRows() {
  const tables = {
    rvnone: `
      @t != ""|- ; "" != @t|- ; @t:lower != ""|- ; @t:length != ""|- ; @t:length = 0|- ; @t:length < 1|- ; @n != ""|- ; @n != null|- ; @b != ""|-
      @b != null|- ; @r != ""|- ; @sm != ""|- ; @sm != null|- ; @rm != ""|- ; @sm:each != ""|-
      @sm:length != 0|- ; @rm:length != 0|- ; @sm = "a"|- ; @sm:each = "a"|- ; @rm = "a"|- ; @sm:each = "[]"|-
      @sm != "a"|abce ; @sm = ""|abce
      t != @t|ab ; @t != t|ab ; t != @t:lower|ab ; @t:lower != t|ab ; t != @n|ab ; t != @sm|ab ; n != @n|abce
      r != @r|abc ; r != @rm|abc ; r = @rm|e ; t = @sm|ce ; n != @sm:length|ab`,
    rvblank: `
      @t != ""|- ; @t:lower != ""|- ; @r != ""|- ; @n != null|abce ; @sm:length != 0|- ; @sm = "a"|-
      t != @t|ab ; t != @t:lower|ab ; n != @n|ab ; r != @r|abc`,
  };
  const rows = Object.entries(tables).flatMap(([name, table]) => table.trim().split(/\n|;/).map((row) => {
    const [filter, records] = row.trim().split("|");
    return [filter.replace(/@/g, `@collection.${name}.`), records];
  }));
  return [...rows, ["t != @collection.rvnobody.email", "ab"], ['@collection.rvnobody.email != ""', "-"]];
}

// [filter, PocketBase's records, slonbase's]: differences that are meant, see
// docs/migrating-from-pocketbase.md
const RULE_DIFFERENCES = [
  ['sm = "a"', "-", "a"], ['sm ?= "a"', "-", "ab"], ['sm != "a"', "abce", "ce"], ['sm ?!= "a"', "abce", "bce"],
  ['sm = ""', "-", "ce"], ['sm != ""', "abce", "ab"],
  ['b = ""', "-", "bce"], ['b != ""', "abce", "a"],
  ["j.k = null", "e", "ce"], ["j.k != null", "abc", "ab"],
];

// rules compared through a list, as each of the three callers
const CALLER_RULES = [
  "rm.id ?= @request.auth.teams.id", "rm.id = @request.auth.teams.id", "rm.id != @request.auth.teams.id",
  "rm.id ?!= @request.auth.teams.id", "rm.id ?~ @request.auth.teams.id", "rm.id ~ @request.auth.teams.id",
  "rm.id !~ @request.auth.teams.id", "rm.id ?> @request.auth.teams.id", "rm.id > @request.auth.teams.id",
  "rm = @request.auth.teams", "rm != @request.auth.teams", "@request.auth.teams ~ r",
  "r.name = @request.auth.team.name", "r.name != @request.auth.team.name", "t != @request.auth.team.name",
  "t !~ @request.auth.team.name", "d != @request.auth.since", "n >= @request.auth.lvl",
  "@request.auth.lvl < 5", '@request.auth.role !~ "banned"',
  "n <= @request.auth.role", "@request.auth.role >= n",
  "rm.tags ?= @request.auth.teams.tags", "rm.tags ?~ @request.auth.teams.tags",
];

// [PocketBase's records, slonbase's] for a guest, whose list of teams slonbase reads as empty
const GUEST_DIFFERENCES = {
  "rm = @request.auth.teams": ["-", "e"],
  "rm != @request.auth.teams": ["abce", "abc"],
};

// [PocketBase's records, slonbase's] by rule and caller (0 the guest, then u1 to u3): an empty
// value of the request orders nothing against a number, a list without items equals nothing in
// pairs, and the lists at the end of two paths are compared item by item
const CALLER_DIFFERENCES = {
  "rm.id ?= @request.auth.teams.id": { 3: ["e", "-"] },
  "rm.id = @request.auth.teams.id": { 3: ["e", "-"] },
  "n <= @request.auth.role": { 3: ["abce", "-"] },
  "@request.auth.role >= n": { 3: ["abce", "-"] },
  "rm.tags ?= @request.auth.teams.tags": { 0: ["e", "ce"], 2: ["b", "ab"], 3: ["e", "-"] },
  "rm.tags ?~ @request.auth.teams.tags": { 2: ["b", "ab"] },
};

// create rules that follow a submitted relation, each tried with three bodies
const BODY_RULES = [
  "@request.body.r.flag != true", "@request.body.r.flag = true", '@request.body.rm.name != "a"',
  '@request.body.rm.name ?= "a"', '@request.body.rm.name !~ "a"',
];

async function checkRules(urls, tokens) {
  const matched = async (i, token, query) => {
    const r = await call(urls[i], token, "GET", `/api/collections/rvitems/records?perPage=50&${query}`);
    if (r.status !== 200) return String(r.status);
    return r.json.items.map((x) => x.id.slice(-1)).sort().join("") || "-";
  };
  let failed = 0;
  let passed = 0;
  const check = (name, got, want) => {
    if (got === want) passed++;
    else {
      failed++;
      console.log("DIFF", name, `got ${got}, expected ${want}`);
    }
  };
  const same = [...ruleRows(), ...lookupRows()].map(([f, r]) => [f, r, r]);
  const rows = [...same, ...RULE_DIFFERENCES];
  for (const [filter, pb, sb] of rows) {
    const query = "e=&filter=" + encodeURIComponent(filter);
    const [a, b] = await Promise.all([0, 1].map((i) => matched(i, tokens[i], query)));
    check(`pocketbase ${filter}`, a, pb);
    check(`slonbase ${filter}`, b, sb);
  }

  const viewFilters = ["rvnone", "rvblank"].flatMap((name) => ["name", "spot.lon"].flatMap((column) =>
    [`${column} != @collection.${name}.t`, `@collection.${name}.t != ${column}`]));
  for (const filter of viewFilters) {
    const query = "?filter=" + encodeURIComponent(filter);
    const [a, b] = await Promise.all(urls.map(async (u, i) => {
      const r = await call(u, tokens[i], "GET", "/api/collections/rvview/records" + query);
      if (r.status !== 200) return String(r.status);
      return r.json.items.map((x) => x.id.slice(-1)).sort().join("") || "-";
    }));
    check(`pocketbase view ${filter}`, a, "a");
    check(`slonbase view ${filter}`, b, "a");
  }

  const setRules = (rules) => Promise.all(urls.map(async (u, i) => {
    const r = await call(u, tokens[i], "PATCH", "/api/collections/rvitems", rules);
    if (r.status !== 200) throw new Error(`${u} rules: ${JSON.stringify(r.json)}`);
  }));
  const callers = await Promise.all(["u1", "u2", "u3"].map((name) => Promise.all(urls.map(async (u) => {
    const r = await call(u, null, "POST", "/api/collections/rvusers/auth-with-password",
      { identity: `${name}@example.com`, password: PW });
    return r.json.token;
  }))));
  for (const rule of CALLER_RULES) {
    await setRules({ listRule: rule });
    for (const [n, caller] of [[null, null], ...callers].entries()) {
      const [a, b] = await Promise.all([0, 1].map((i) => matched(i, caller[i], "")));
      const meant = (n === 0 && GUEST_DIFFERENCES[rule]) || CALLER_DIFFERENCES[rule]?.[n];
      if (meant) check(`rule ${rule}, caller ${n}`, `${a} ${b}`, meant.join(" "));
      else check(`rule ${rule}, caller ${n}`, b, a);
    }
  }
  const bodies = [{ r: relId(1), rm: [relId(1), relId(2)] }, { r: relId(2), rm: [relId(2)] }, {}];
  for (const rule of BODY_RULES) {
    await setRules({ listRule: "", createRule: rule });
    for (const body of bodies) {
      const [a, b] = await Promise.all(urls.map((u) => call(u, null, "POST", "/api/collections/rvitems/records", body)));
      check(`createRule ${rule} ${JSON.stringify(body)}`, b.status, a.status);
    }
  }
  return { passed, failed };
}

// an error's comparable part: which fields failed, with which codes (batch errors nest them)
function errorShape(json) {
  const codes = (d) => {
    if (!d || typeof d !== "object") return d === undefined ? null : typeof d;
    if (typeof d.code === "string") return d.code;
    const o = {};
    for (const k of Object.keys(d).sort()) if (k !== "message") o[k] = codes(d[k]);
    return o;
  };
  return json && typeof json === "object" ? { data: codes(json.data) } : typeof json;
}

// values that differ between the two servers by nature
function normalize(v, key) {
  if (Array.isArray(v)) return v.map((x) => normalize(x, key));
  if (v && typeof v === "object") {
    const o = {};
    for (const k of Object.keys(v).sort()) {
      if (["created", "updated", "token", "collectionId"].includes(k)) {
        o[k] = typeof v[k];
        continue;
      }
      o[k] = normalize(v[k], k);
    }
    return o;
  }
  return v;
}

async function main() {
  if (seed) {
    await seedServer(pbURL);
    await seedServer(sbURL);
    await seedRules(pbURL);
    await seedRules(sbURL);
    console.log("seeded");
  }
  if (fuzzCount) {
    await seedFuzz(pbURL);
    await seedFuzz(sbURL);
    console.log(`fuzz: ${fuzzCount} documents`);
  }
  const tokens = [await login(pbURL), await login(sbURL)];
  const memberTokens = [await memberLogin(pbURL), await memberLogin(sbURL)];
  let failed = 0;
  let passed = 0;
  if (seed && (!only || only === "rules")) ({ passed, failed } = await checkRules([pbURL, sbURL], tokens));
  for (const [name, method, path, body, auth = true, shape = (j) => j] of cases()) {
    if (only && !name.includes(only)) continue;
    const token = (i) => (auth === "member" ? memberTokens[i] : auth ? tokens[i] : null);
    const [a, b] = await Promise.all(
      [pbURL, sbURL].map((u, i) => call(u, token(i), method, path, body))
    );
    const statusOk = a.status === b.status;
    // error messages differ in wording: errors are compared by their fields' codes
    const compared = (r) => (r.status < 300 ? normalize(shape(r.json)) : errorShape(r.json));
    const ja = JSON.stringify(compared(a));
    const jb = JSON.stringify(compared(b));
    if (statusOk && ja === jb) {
      passed++;
      if (verbose) console.log("ok  ", name);
      continue;
    }
    failed++;
    console.log("DIFF", name, `(${method} ${path})`);
    console.log("  pocketbase:", a.status, JSON.stringify(a.json).slice(0, 600));
    console.log("  slonbase:  ", b.status, JSON.stringify(b.json).slice(0, 600));
    if (Array.isArray(a.json?.items) && Array.isArray(b.json?.items)) {
      for (let i = 0; i < Math.max(a.json.items.length, b.json.items.length); i++) {
        const x = JSON.stringify(normalize(a.json.items[i]));
        const y = JSON.stringify(normalize(b.json.items[i]));
        if (x !== y) {
          console.log(`  item ${i}:\n    pb ${x}\n    sb ${y}`);
        }
      }
    }
  }
  console.log(`${passed} same, ${failed} different`);
  process.exit(failed ? 1 : 0);
}

main().catch((e) => {
  console.error(e);
  process.exit(2);
});
