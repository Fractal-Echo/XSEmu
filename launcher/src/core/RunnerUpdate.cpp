#include "RunnerUpdate.h"

#include "Paths.h"
#include "Release.h"

#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QHostAddress>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QNetworkAccessManager>
#include <QNetworkReply>
#include <QNetworkRequest>
#include <QRegularExpression>
#include <QSaveFile>
#include <QUrl>

#include <utility>

namespace {

// A check that hangs must not leave the page saying "Checking" forever.
constexpr int kTimeoutMs = 15000;

QString hexDigest(const QJsonValue& value)
{
    static const QRegularExpression notHex(QStringLiteral("[^0-9a-f]"));
    QString s = value.toString().trimmed().toLower();
    if (s.startsWith(QLatin1String("sha256:")))
        s = s.mid(7);
    return s.size() == 64 && !s.contains(notHex) ? s : QString();
}

// The "owner/name" a REST path needs, from the repository a spec names on its forge. Empty for a
// source on no forge (a feed's local checkout): there is no API to ask about it.
QString repoPath(const RunnerSpec& spec)
{
    QString path = spec.repo.trimmed();
    if (path.startsWith(QLatin1String("https://github.com/"), Qt::CaseInsensitive))
        path = path.mid(19);
    else if (path.contains(QLatin1String("://")) || QDir::isAbsolutePath(path))
        return {};
    if (path.endsWith(QLatin1String(".git"), Qt::CaseInsensitive))
        path.chop(4);
    const QStringList parts = path.split(QLatin1Char('/'), Qt::SkipEmptyParts);
    return parts.size() == 2 ? parts.join(QLatin1Char('/')) : QString();
}

// One GET of the repository's REST API. GitHub and Gitea/Forgejo name the same resources under
// /repos/{owner}/{repo}/ and answer in the same shapes as far as a check reads them; they differ in
// where the API lives (RunnerUpdate::apiBase) and how a page size is asked for.
QNetworkRequest apiRequest(const RunnerSpec& spec, const QString& endpoint, int count)
{
    QUrl url = RunnerUpdate::apiBase(spec);
    QString path = url.path();
    if (path.endsWith(QLatin1Char('/')))
        path.chop(1);
    url.setPath(path + QStringLiteral("/repos/%1/%2").arg(repoPath(spec), endpoint));
    const bool github = spec.forge.isEmpty();
    if (count > 0) {
        QString query = (github ? QStringLiteral("per_page=%1") : QStringLiteral("limit=%1")).arg(count);
        if (!github && endpoint == QLatin1String("commits"))
            query += QStringLiteral("&stat=false&verification=false&files=false"); // the ids and dates only
        url.setQuery(query);
    }
    QNetworkRequest request(url);
    request.setHeader(QNetworkRequest::UserAgentHeader, QStringLiteral("XSEmuLauncher/%1").arg(QStringLiteral(XSEMU_VERSION)));
    request.setRawHeader("Accept", github ? "application/vnd.github+json" : "application/json");
    request.setAttribute(QNetworkRequest::RedirectPolicyAttribute, QNetworkRequest::NoLessSafeRedirectPolicy);
    request.setTransferTimeout(kTimeoutMs);
    return request;
}

// Why an API request was not answered, for the quiet error line.
QString refusal(const RunnerSpec& spec, int status, const QString& errorString)
{
    if (status == 403 || status == 429)
        return QStringLiteral("%1's rate limit was reached").arg(spec.forgeName());
    if (status > 0)
        return QStringLiteral("%1 answered %2").arg(spec.forgeName()).arg(status);
    return RunnerSpec::forPeople(errorString);
}

QString suffixOf(const QString& name)
{
    if (name.endsWith(QLatin1String(".tar.gz"), Qt::CaseInsensitive))
        return QStringLiteral(".tar.gz");
    const int dot = name.lastIndexOf(QLatin1Char('.'));
    return dot > 0 ? name.mid(dot).toLower() : QString();
}

// The pinned asset's name as the release `tag` would name it: the pinned version (the tag less a
// leading v) moved to the new one, and each commit id in it (7 to 40 hex digits between separators)
// any commit id of the same length: VIctory-SandBar-0.3.0-e8d65e5a.zip -> VIctory-SandBar-0.4.0-<8 hex>.zip.
// scripts/pin_runners.py (asset_pattern) follows the same rule.
QRegularExpression assetShape(const QString& pinned, const QString& pinnedTag, const QString& tag)
{
    const auto plain = [](const QString& t) { return t.startsWith(QLatin1Char('v'), Qt::CaseInsensitive) ? t.mid(1) : t; };
    static const QRegularExpression commit(QStringLiteral("(?<![0-9A-Za-z])[0-9a-f]{7,40}(?![0-9A-Za-z])"));
    const auto shape = [](const QString& part) {
        QString out;
        qsizetype last = 0;
        for (auto it = commit.globalMatch(part); it.hasNext();) {
            const QRegularExpressionMatch m = it.next();
            out += QRegularExpression::escape(part.mid(last, m.capturedStart() - last)) + QStringLiteral("[0-9a-f]{%1}").arg(m.capturedLength());
            last = m.capturedEnd();
        }
        return out + QRegularExpression::escape(part.mid(last));
    };
    const QString version = plain(pinnedTag);
    const QStringList parts = version.isEmpty() ? QStringList{pinned} : pinned.split(version);
    QStringList shaped;
    for (const QString& part : parts)
        shaped << shape(part);
    return QRegularExpression(QRegularExpression::anchoredPattern(shaped.join(QRegularExpression::escape(plain(tag)))));
}

// The asset of a release that stands in for the pinned one: the same name, else the pinned name with
// its version replaced by the new tag, else the one name of the pinned name's shape (assetShape), else
// the one asset with the pinned asset's kind of file.
// The download address an answer names: https, or this machine (a file, or plain http to it: the
// tests' servers). Anything else leaves the release without an asset, so no update is offered from it.
QString downloadable(const QJsonValue& value)
{
    const QString text = value.toString();
    const QUrl url(text);
    if (url.isValid() && url.isLocalFile())
        return text;
    if (!url.isValid() || url.host().isEmpty())
        return {};
    if (url.scheme() == QLatin1String("https"))
        return text;
    const bool local = url.host() == QLatin1String("localhost") || QHostAddress(url.host()).isLoopback();
    return url.scheme() == QLatin1String("http") && local ? text : QString();
}

QJsonObject pickAsset(const QJsonArray& assets, const RunnerSpec& spec, const QString& tag)
{
    QList<QJsonObject> usable;
    for (const QJsonValue& value : assets) {
        const QJsonObject o = value.toObject();
        if (o.value(QLatin1String("name")).toString().isEmpty())
            continue;
        if (o.value(QLatin1String("state")).toString(QLatin1String("uploaded")) != QLatin1String("uploaded"))
            continue;
        usable << o;
    }
    const auto byName = [&usable](const QString& name) {
        for (const QJsonObject& o : usable) {
            if (o.value(QLatin1String("name")).toString() == name)
                return o;
        }
        return QJsonObject{};
    };
    if (const QJsonObject exact = byName(spec.assetName); !exact.isEmpty())
        return exact;
    if (!spec.releaseTag.isEmpty() && spec.assetName.contains(spec.releaseTag)) {
        QString expected = spec.assetName;
        expected.replace(spec.releaseTag, tag);
        if (const QJsonObject renamed = byName(expected); !renamed.isEmpty())
            return renamed;
    }
    if (!spec.assetName.isEmpty() && !spec.releaseTag.isEmpty()) {
        const QRegularExpression shape = assetShape(spec.assetName, spec.releaseTag, tag);
        QList<QJsonObject> shaped;
        for (const QJsonObject& o : usable) {
            if (shape.match(o.value(QLatin1String("name")).toString()).hasMatch())
                shaped << o;
        }
        if (shaped.size() == 1)
            return shaped.first();
    }
    const QString suffix = suffixOf(spec.assetName);
    if (!suffix.isEmpty()) {
        QList<QJsonObject> sameKind;
        for (const QJsonObject& o : usable) {
            if (o.value(QLatin1String("name")).toString().endsWith(suffix, Qt::CaseInsensitive))
                sameKind << o;
        }
        if (sameKind.size() == 1)
            return sameKind.first();
    }
    return {};
}

// Empty when the body is a release; else why it is not.
QString readRelease(const QByteArray& body, const RunnerSpec& spec, RunnerUpdate::Entry* entry)
{
    QJsonParseError error{};
    const QJsonDocument doc = QJsonDocument::fromJson(body, &error);
    if (error.error != QJsonParseError::NoError || !doc.isObject())
        return QStringLiteral("%1's answer was not a release").arg(spec.forgeName());
    const QJsonObject release = doc.object();
    const QString tag = release.value(QLatin1String("tag_name")).toString().trimmed();
    if (tag.isEmpty())
        return QStringLiteral("the release has no tag");
    entry->kind = RunnerUpdate::Kind::Release;
    entry->tag = tag;
    entry->prerelease = release.value(QLatin1String("prerelease")).toBool();
    entry->publishedAt = QDateTime::fromString(release.value(QLatin1String("published_at")).toString(), Qt::ISODate);
    const QJsonObject asset = pickAsset(release.value(QLatin1String("assets")).toArray(), spec, tag);
    if (asset.isEmpty())
        return {}; // a release nothing here can take: version() stays empty and no update is offered
    entry->assetName = asset.value(QLatin1String("name")).toString();
    entry->assetUrl = downloadable(asset.value(QLatin1String("browser_download_url")));
    // Assets uploaded before GitHub published digests have none, and Gitea and Forgejo publish none:
    // the update is then unverified.
    entry->sha256 = hexDigest(asset.value(QLatin1String("digest")));
    return {};
}

bool readCommitObject(const QJsonObject& object, RunnerUpdate::Entry* entry)
{
    static const QRegularExpression notHex(QStringLiteral("[^0-9a-f]"));
    const QString sha = object.value(QLatin1String("sha")).toString().trimmed().toLower();
    if (sha.size() != 40 || sha.contains(notHex))
        return false;
    entry->kind = RunnerUpdate::Kind::Commit;
    entry->commit = sha;
    entry->publishedAt = QDateTime::fromString(object.value(QLatin1String("commit")).toObject()
                                                   .value(QLatin1String("committer")).toObject()
                                                   .value(QLatin1String("date")).toString(),
                                               Qt::ISODate);
    return true;
}

QString readCommit(const QByteArray& body, const RunnerSpec& spec, RunnerUpdate::Entry* entry)
{
    const QJsonDocument doc = QJsonDocument::fromJson(body);
    if (!doc.isArray())
        return QStringLiteral("%1's answer was not a list of commits").arg(spec.forgeName());
    entry->kind = RunnerUpdate::Kind::Commit;
    const QJsonArray commits = doc.array();
    if (commits.isEmpty())
        return {};
    if (!readCommitObject(commits.first().toObject(), entry))
        return QStringLiteral("the newest commit has no id");
    return {};
}

QJsonObject entryToJson(const RunnerUpdate::Entry& entry)
{
    QJsonObject o{{QStringLiteral("kind"), entry.kind == RunnerUpdate::Kind::Release ? QStringLiteral("release") : QStringLiteral("commit")}};
    if (entry.kind == RunnerUpdate::Kind::Release) {
        o.insert(QStringLiteral("tag"), entry.tag);
        o.insert(QStringLiteral("asset"), entry.assetName);
        o.insert(QStringLiteral("url"), entry.assetUrl);
        o.insert(QStringLiteral("sha256"), entry.sha256);
        o.insert(QStringLiteral("prerelease"), entry.prerelease);
    } else {
        o.insert(QStringLiteral("commit"), entry.commit);
        o.insert(QStringLiteral("tag"), entry.tag);
    }
    if (entry.publishedAt.isValid())
        o.insert(QStringLiteral("publishedAt"), entry.publishedAt.toUTC().toString(Qt::ISODate));
    if (!entry.from.isEmpty())
        o.insert(QStringLiteral("from"), entry.from);
    return o;
}

RunnerUpdate::Entry entryFromJson(const QJsonObject& o)
{
    RunnerUpdate::Entry entry;
    const QString kind = o.value(QLatin1String("kind")).toString();
    if (kind == QLatin1String("release")) {
        entry.kind = RunnerUpdate::Kind::Release;
        entry.tag = o.value(QLatin1String("tag")).toString();
        entry.assetName = o.value(QLatin1String("asset")).toString();
        entry.assetUrl = o.value(QLatin1String("url")).toString();
        entry.sha256 = o.value(QLatin1String("sha256")).toString();
        entry.prerelease = o.value(QLatin1String("prerelease")).toBool();
    } else if (kind == QLatin1String("commit")) {
        entry.kind = RunnerUpdate::Kind::Commit;
        entry.commit = o.value(QLatin1String("commit")).toString();
        entry.tag = o.value(QLatin1String("tag")).toString();
    }
    entry.publishedAt = QDateTime::fromString(o.value(QLatin1String("publishedAt")).toString(), Qt::ISODate);
    entry.from = RunnerSpec::forPeople(o.value(QLatin1String("from")).toString());
    return entry;
}

// A whole page of releases, in the order GitHub lists them (newest first). Releases whose asset this
// launcher cannot take are left out: there is nothing to install for them.
QList<RunnerUpdate::Entry> readReleaseList(const QByteArray& body, const RunnerSpec& spec, QString* why)
{
    const QJsonDocument doc = QJsonDocument::fromJson(body);
    if (!doc.isArray()) {
        *why = QStringLiteral("%1's answer was not a list of releases").arg(spec.forgeName());
        return {};
    }
    QList<RunnerUpdate::Entry> out;
    for (const QJsonValue& value : doc.array()) {
        const QJsonObject release = value.toObject();
        if (release.value(QLatin1String("draft")).toBool())
            continue;
        const QString tag = release.value(QLatin1String("tag_name")).toString().trimmed();
        if (tag.isEmpty())
            continue;
        const QJsonObject asset = pickAsset(release.value(QLatin1String("assets")).toArray(), spec, tag);
        if (asset.isEmpty())
            continue;
        RunnerUpdate::Entry entry;
        entry.kind = RunnerUpdate::Kind::Release;
        entry.tag = tag;
        entry.prerelease = release.value(QLatin1String("prerelease")).toBool();
        entry.publishedAt = QDateTime::fromString(release.value(QLatin1String("published_at")).toString(), Qt::ISODate);
        entry.assetName = asset.value(QLatin1String("name")).toString();
        entry.assetUrl = downloadable(asset.value(QLatin1String("browser_download_url")));
        entry.sha256 = hexDigest(asset.value(QLatin1String("digest")));
        if (!entry.version().isEmpty())
            out << entry;
    }
    return out;
}

QList<RunnerUpdate::Entry> readTagList(const QByteArray& body, const RunnerSpec& spec, QString* why)
{
    const QJsonDocument doc = QJsonDocument::fromJson(body);
    if (!doc.isArray()) {
        *why = QStringLiteral("%1's answer was not a list of tags").arg(spec.forgeName());
        return {};
    }
    QList<RunnerUpdate::Entry> out;
    for (const QJsonValue& value : doc.array()) {
        const QJsonObject tag = value.toObject();
        const QString name = tag.value(QLatin1String("name")).toString().trimmed();
        RunnerUpdate::Entry entry;
        if (name.isEmpty() || !readCommitObject(tag.value(QLatin1String("commit")).toObject(), &entry))
            continue;
        entry.tag = name;
        out << entry;
    }
    return out;
}

QList<RunnerUpdate::Entry> readCommitList(const QByteArray& body, const RunnerSpec& spec, QString* why)
{
    const QJsonDocument doc = QJsonDocument::fromJson(body);
    if (!doc.isArray()) {
        *why = QStringLiteral("%1's answer was not a list of commits").arg(spec.forgeName());
        return {};
    }
    QList<RunnerUpdate::Entry> out;
    for (const QJsonValue& value : doc.array()) {
        RunnerUpdate::Entry entry;
        if (readCommitObject(value.toObject(), &entry))
            out << entry;
    }
    return out;
}

QList<qint64> numericParts(const QString& tag)
{
    QString text = tag.trimmed();
    if (text.startsWith(QLatin1Char('v')) || text.startsWith(QLatin1Char('V')))
        text.remove(0, 1);
    QList<qint64> parts;
    for (const QString& part : text.split(QRegularExpression(QStringLiteral("[^0-9]+")), Qt::SkipEmptyParts)) {
        bool ok = false;
        const qint64 n = part.toLongLong(&ok);
        if (!ok || parts.size() == 8)
            return {};
        parts << n;
    }
    return parts;
}

}

QString RunnerUpdate::Entry::version() const
{
    switch (kind) {
    case Kind::Release: return assetName.isEmpty() || assetUrl.isEmpty() ? QString() : tag;
    case Kind::Commit: return commit.isEmpty() ? QString() : QStringLiteral("commit ") + commit.left(7);
    case Kind::None: break;
    }
    return {};
}

bool RunnerUpdate::Entry::verified() const
{
    if (kind == Kind::Commit)
        return commit.size() == 40 && from.isEmpty(); // a mirror could list a commit its source never had
    return kind == Kind::Release && sha256.size() == 64;
}

bool RunnerUpdate::Entry::isNewerThan(const QString& installed) const
{
    const QString current = installed.trimmed();
    if (version().isEmpty() || current.isEmpty())
        return false;
    if (kind == Kind::Commit)
        return !commit.startsWith(current, Qt::CaseInsensitive) && !current.startsWith(commit, Qt::CaseInsensitive);
    return isNewerTag(tag, current);
}

RunnerUpdate::RunnerUpdate(QObject* parent)
    : QObject(parent)
    , m_net(new QNetworkAccessManager(this))
{
    load();
}

QUrl RunnerUpdate::apiBase(const RunnerSpec& spec)
{
    if (!spec.forge.isEmpty()) {
        QString forge = spec.forge.trimmed();
        while (forge.endsWith(QLatin1Char('/')))
            forge.chop(1);
        return QUrl(forge + QStringLiteral("/api/v1"));
    }
    QString base = qEnvironmentVariable("XSEMU_GITHUB_API").trimmed();
    if (base.isEmpty())
        base = QStringLiteral("https://api.github.com");
    return QUrl(base);
}

bool RunnerUpdate::isNewerTag(const QString& candidate, const QString& installed)
{
    const QString a = candidate.trimmed();
    const QString b = installed.trimmed();
    if (a.isEmpty() || b.isEmpty())
        return false;
    const ReleaseVersion va = ReleaseVersion::parse(a);
    const ReleaseVersion vb = ReleaseVersion::parse(b);
    if (va.valid() && vb.valid())
        return newerThan(a, b);
    const QList<qint64> pa = numericParts(a);
    const QList<qint64> pb = numericParts(b);
    if (pa.isEmpty() || pb.isEmpty())
        return false;
    for (int i = 0; i < qMin(pa.size(), pb.size()); ++i) {
        if (pa[i] != pb[i])
            return pa[i] > pb[i];
    }
    return pa.size() > pb.size();
}

QString RunnerUpdate::cachePath() const { return QDir(Paths::launcherDataDir()).filePath(QStringLiteral("runner-updates.json")); }

void RunnerUpdate::load()
{
    m_entries.clear();
    m_checkedAt = {};
    m_quietError.clear();
    m_simulated = false;
    QFile f(cachePath());
    if (!f.open(QIODevice::ReadOnly))
        return;
    const QJsonObject root = QJsonDocument::fromJson(f.readAll()).object();
    m_checkedAt = QDateTime::fromString(root.value(QLatin1String("checkedAt")).toString(), Qt::ISODate);
    m_versions.clear();
    m_versionsAt.clear();
    m_versionsError.clear();
    const QJsonObject runners = root.value(QLatin1String("runners")).toObject();
    for (auto it = runners.begin(); it != runners.end(); ++it) {
        const QJsonObject o = it.value().toObject();
        const Entry entry = entryFromJson(o);
        if (!entry.version().isEmpty())
            m_entries.insert(it.key(), entry);
        const QJsonArray versions = o.value(QLatin1String("versions")).toArray();
        if (!versions.isEmpty() || o.contains(QLatin1String("versionsAt"))) {
            QList<Entry> list;
            for (const QJsonValue& v : versions) {
                const Entry listed = entryFromJson(v.toObject());
                if (!listed.version().isEmpty())
                    list << listed;
            }
            m_versions.insert(it.key(), list);
            m_versionsAt.insert(it.key(), QDateTime::fromString(o.value(QLatin1String("versionsAt")).toString(), Qt::ISODate));
        }
    }
}

bool RunnerUpdate::check(const QList<const RunnerSpec*>& runners)
{
    if (m_outstanding > 0)
        return false;
    QList<const RunnerSpec*> todo;
    QStringList seen;
    for (const RunnerSpec* runner : runners) {
        if (!runner || runner->shipsWithLauncher() || seen.contains(runner->id) || repoPath(*runner).isEmpty() || !runner->replacedBy.isEmpty())
            continue;
        if (runner->install != RunnerSpec::Install::ReleaseAsset && runner->install != RunnerSpec::Install::BuildFromSource)
            continue;
        seen << runner->id;
        todo << runner;
    }
    if (todo.isEmpty())
        return false;
    if (m_simulated) {
        // a real pass replaces invented screenshot results rather than mixing with them
        m_entries.clear();
        m_checkedAt = {};
        m_simulated = false;
    }
    m_anyFailed = false;
    m_firstError.clear();
    m_quietError.clear();
    for (const RunnerSpec* runner : std::as_const(todo))
        ask(Pending{runner->id, *runner});
    emit changed(); // after the requests are counted, so the page shows it is asking from the first moment
    return true;
}

void RunnerUpdate::ask(const Pending& pending)
{
    const RunnerSpec at = pending.spec.homes().at(pending.home);
    const QNetworkRequest request = at.install == RunnerSpec::Install::ReleaseAsset ? apiRequest(at, QStringLiteral("releases/latest"), 0)
                                                                                    : apiRequest(at, QStringLiteral("commits"), 1);
    QNetworkReply* reply = m_net->get(request);
    ++m_outstanding;
    connect(reply, &QNetworkReply::finished, this, [this, reply, pending] { answer(reply, pending); });
}

bool RunnerUpdate::askNext(Pending pending)
{
    // A copy lags its source, so its newest commit may be older than the pin: commits are only taken
    // from the runner's own home.
    if (pending.spec.install != RunnerSpec::Install::ReleaseAsset)
        return false;
    const QList<RunnerSpec> homes = pending.spec.homes();
    while (++pending.home < homes.size()) {
        if (!repoPath(homes.at(pending.home)).isEmpty()) {
            ask(pending);
            return true;
        }
    }
    return false;
}

void RunnerUpdate::answer(QNetworkReply* reply, Pending pending)
{
    reply->deleteLater();
    --m_outstanding;
    const RunnerSpec at = pending.spec.homes().at(pending.home);
    const int status = reply->attribute(QNetworkRequest::HttpStatusCodeAttribute).toInt();
    const QByteArray body = reply->readAll();
    const bool answered = reply->error() == QNetworkReply::NoError && status >= 200 && status < 300;
    Entry entry;
    QString why;
    if (answered)
        why = at.install == RunnerSpec::Install::ReleaseAsset ? readRelease(body, at, &entry) : readCommit(body, at, &entry);
    else if (status != 404)
        why = refusal(at, status, reply->errorString());
    // a copy with nothing to install says nothing about the home that failed before it
    if (answered && why.isEmpty() && entry.version().isEmpty() && pending.home > 0 && !pending.firstError.isEmpty())
        why = QStringLiteral("%1 has no release this launcher can install").arg(at.sourceLabel());
    if (answered && why.isEmpty()) {
        if (pending.home > 0) {
            // A mirror's digest is the mirror's word, not the project's: what it offers is unverified.
            entry.from = at.sourceLabel();
            entry.sha256.clear();
        }
        if (entry.version().isEmpty())
            m_entries.remove(pending.id);
        else
            m_entries.insert(pending.id, entry);
    } else {
        // A home that failed (a network error, a timeout, any HTTP error, an answer that is not a
        // release) hands the question to the next one; 404 everywhere is "no releases", not a failure.
        if (!why.isEmpty()) {
            pending.allNotFound = false;
            if (pending.firstError.isEmpty())
                pending.firstError = why;
        }
        if (askNext(pending)) {
            emit changed();
            return;
        }
        if (pending.allNotFound) {
            m_entries.remove(pending.id);
        } else {
            m_anyFailed = true;
            if (m_firstError.isEmpty())
                m_firstError = pending.firstError;
        }
    }
    if (m_outstanding == 0)
        finishPass();
    else
        emit changed();
}

bool RunnerUpdate::fetchVersions(const RunnerSpec& spec)
{
    // a runner the user added only ever installs the commit they imported: there is no version to pick
    if (spec.custom || m_simulated || m_fetches.contains(spec.id))
        return false;
    if (repoPath(spec).isEmpty())
        return false;
    ListFetch fetch;
    fetch.spec = spec;
    m_fetches.insert(spec.id, fetch);
    m_versionsError.remove(spec.id);
    askLists(spec.id);
    emit versionsChanged(spec.id); // the dialog says it is asking
    return true;
}

void RunnerUpdate::askLists(const QString& id)
{
    ListFetch& fetch = m_fetches[id];
    const RunnerSpec at = fetch.spec.homes().at(fetch.home);
    fetch.failed = false;
    fetch.error.clear();
    fetch.releases.clear();
    fetch.tags.clear();
    fetch.commits.clear();
    if (at.install == RunnerSpec::Install::ReleaseAsset) {
        fetch.outstanding = 1;
        askList(at, id, ListKind::Releases);
    } else {
        fetch.outstanding = 2;
        askList(at, id, ListKind::Tags);
        askList(at, id, ListKind::Commits);
    }
}

void RunnerUpdate::askList(const RunnerSpec& at, const QString& id, ListKind kind)
{
    const QString endpoint = kind == ListKind::Releases ? QStringLiteral("releases")
                             : kind == ListKind::Tags   ? QStringLiteral("tags")
                                                        : QStringLiteral("commits");
    const QNetworkRequest request = apiRequest(at, endpoint, 20);
    QNetworkReply* reply = m_net->get(request);
    connect(reply, &QNetworkReply::finished, this, [this, reply, id, kind] { answerList(reply, id, kind); });
}

void RunnerUpdate::answerList(QNetworkReply* reply, const QString& id, ListKind kind)
{
    reply->deleteLater();
    auto it = m_fetches.find(id);
    if (it == m_fetches.end())
        return;
    const RunnerSpec at = it->spec.homes().at(it->home);
    const int status = reply->attribute(QNetworkRequest::HttpStatusCodeAttribute).toInt();
    const QByteArray body = reply->readAll();
    if (reply->error() != QNetworkReply::NoError || status < 200 || status >= 300) {
        it->failed = true;
        if (it->error.isEmpty())
            it->error = status == 404 ? QStringLiteral("the repository was not found") : refusal(at, status, reply->errorString());
    } else {
        QString why;
        QList<Entry> parsed;
        if (kind == ListKind::Releases)
            parsed = readReleaseList(body, at, &why);
        else if (kind == ListKind::Tags)
            parsed = readTagList(body, at, &why);
        else
            parsed = readCommitList(body, at, &why);
        if (!why.isEmpty()) {
            it->failed = true;
            if (it->error.isEmpty())
                it->error = why;
        } else if (kind == ListKind::Releases) {
            it->releases = parsed;
        } else if (kind == ListKind::Tags) {
            it->tags = parsed;
        } else {
            it->commits = parsed;
        }
    }
    --it->outstanding;
    if (it->outstanding == 0)
        finishList(id);
    else
        emit versionsChanged(id);
}

void RunnerUpdate::finishList(const QString& id)
{
    ListFetch& asking = m_fetches[id];
    const bool empty = !asking.failed && asking.spec.install == RunnerSpec::Install::ReleaseAsset && asking.releases.isEmpty();
    asking.answeredEmpty = asking.answeredEmpty || empty;
    if (asking.failed || empty) {
        // the next home with a repository on a forge is asked for the whole list again, and so is it
        // when this one has no releases (a new home before its first release, as the update check's 404)
        if (asking.firstError.isEmpty())
            asking.firstError = asking.error;
        const QList<RunnerSpec> homes = asking.spec.homes();
        for (int next = asking.home + 1; next < homes.size(); ++next) {
            if (!repoPath(homes.at(next)).isEmpty()) {
                asking.home = next;
                askLists(id);
                emit versionsChanged(id);
                return;
            }
        }
    }
    ListFetch fetch = m_fetches.take(id);
    if (fetch.failed && fetch.answeredEmpty) {
        fetch.failed = false;
        fetch.releases.clear();
    }
    if (fetch.failed) {
        const QString why = fetch.firstError.isEmpty() ? fetch.error : fetch.firstError;
        m_versionsError.insert(id, why.isEmpty() ? QStringLiteral("the list could not be fetched") : why);
        emit versionsChanged(id);
        return;
    }
    if (fetch.home > 0) {
        const QString from = fetch.spec.homes().at(fetch.home).sourceLabel();
        for (QList<Entry>* list : {&fetch.releases, &fetch.tags, &fetch.commits}) {
            for (Entry& entry : *list) {
                entry.from = from;
                entry.sha256.clear();
            }
        }
    }
    QList<Entry> list;
    if (fetch.spec.install == RunnerSpec::Install::ReleaseAsset) {
        list = fetch.releases;
    } else {
        list = fetch.commits;
        for (Entry& entry : list) {
            for (const Entry& tag : fetch.tags) {
                if (tag.commit.startsWith(entry.commit, Qt::CaseInsensitive)) {
                    entry.tag = tag.tag; // a named release of that commit
                    break;
                }
            }
        }
        for (const Entry& tag : fetch.tags) {
            bool listed = false;
            for (const Entry& entry : std::as_const(list)) {
                if (entry.commit.startsWith(tag.commit, Qt::CaseInsensitive)) {
                    listed = true;
                    break;
                }
            }
            if (!listed)
                list << tag;
        }
    }
    m_versions.insert(id, list);
    m_versionsAt.insert(id, QDateTime::currentDateTimeUtc());
    m_versionsError.remove(id);
    save();
    emit versionsChanged(id);
}

void RunnerUpdate::finishPass()
{
    m_quietError = m_anyFailed ? (m_firstError.isEmpty() ? QStringLiteral("the check did not finish") : m_firstError) : QString();
    // The time on the page is the last time every answer came back: a failed pass keeps the previous
    // one so "checked 2 h ago" never reads as if this pass had found nothing new.
    if (!m_anyFailed)
        m_checkedAt = QDateTime::currentDateTimeUtc();
    save();
    emit changed();
    emit finished(!m_anyFailed, m_anyFailed ? QStringLiteral("Couldn't check for updates: %1.").arg(m_quietError) : QString());
}

void RunnerUpdate::save() const
{
    if (m_simulated)
        return;
    QDir().mkpath(QFileInfo(cachePath()).absolutePath());
    QJsonObject runners;
    QStringList ids = m_entries.keys();
    for (const QString& id : m_versions.keys()) {
        if (!ids.contains(id))
            ids << id;
    }
    for (const QString& id : std::as_const(ids)) {
        QJsonObject o;
        const Entry entry = m_entries.value(id);
        if (!entry.version().isEmpty())
            o = entryToJson(entry);
        QJsonArray versions;
        for (const Entry& listed : m_versions.value(id)) {
            if (!listed.version().isEmpty())
                versions.append(entryToJson(listed));
        }
        if (m_versionsAt.contains(id)) {
            o.insert(QStringLiteral("versions"), versions);
            o.insert(QStringLiteral("versionsAt"), m_versionsAt.value(id).toUTC().toString(Qt::ISODate));
        }
        if (!o.isEmpty())
            runners.insert(id, o);
    }
    QSaveFile file(cachePath());
    if (!file.open(QIODevice::WriteOnly))
        return;
    const QJsonObject root{{QStringLiteral("checkedAt"), m_checkedAt.toUTC().toString(Qt::ISODate)},
                           {QStringLiteral("runners"), runners}};
    if (file.write(QJsonDocument(root).toJson(QJsonDocument::Indented)) > 0)
        file.commit();
}

void RunnerUpdate::simulateForScreenshot(const QHash<QString, Entry>& entries, const QDateTime& checkedAt, const QString& quietError,
                                         const QHash<QString, QList<Entry>>& versions)
{
    m_entries = entries;
    m_checkedAt = checkedAt;
    m_quietError = quietError;
    m_versions = versions;
    m_versionsAt.clear();
    for (auto it = versions.cbegin(); it != versions.cend(); ++it)
        m_versionsAt.insert(it.key(), checkedAt);
    m_simulated = true;
    emit changed();
}
