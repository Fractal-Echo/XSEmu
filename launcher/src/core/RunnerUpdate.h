#pragma once

#include "Runner.h"

#include <QDateTime>
#include <QHash>
#include <QList>
#include <QObject>
#include <QString>

class QNetworkAccessManager;
class QNetworkReply;

// What a runner's own repository (on GitHub, or on the Gitea or Forgejo forge its spec names) has
// published past the version installed on this PC: the
// newest release for a ReleaseAsset runner (its tag and the asset to download) or the newest commit
// on the default branch for a BuildFromSource one. The catalog's pin stays the fresh-install default;
// this only reports what upstream has, so a person can choose to update. It can also list the recent
// versions of a runner for the version picker, fetched when the picker opens.
//
// A runner's own forge failing (a network error, a timeout, any HTTP error, an answer that is not a
// release) hands the question to each of its mirrors in turn (RunnerSpec::homes); an answer from one
// names it (Entry::from). 404 from every home means no releases, not a failure.
//
// Nothing is downloaded or installed here. One pass makes one unauthenticated request per runner and
// caches the answers in <launcher data>\runner-updates.json with the time of the last clean check, so
// a start reads them without a request. A 403/429 rate limit or a network failure keeps the previous
// result and shows up as failed() with quietError() set: something to say quietly, never an error to
// act on. A pass must be asked for (launcher start, or the Runners page's button); nothing polls.
class RunnerUpdate : public QObject {
    Q_OBJECT
public:
    enum class Kind { None, Release, Commit };

    struct Entry {
        Kind kind = Kind::None;
        QString tag;       // Release: the tag as the forge writes it ("v0.2.1")
        QString commit;    // Commit: the full sha
        QString assetName; // Release: the asset to download
        QString assetUrl;  // Release: its browser_download_url
        QString sha256;    // Release: lowercase hex of the asset's published digest; empty: none published (always on Gitea/Forgejo)
        QDateTime publishedAt;
        bool prerelease = false; // a release the forge marks as a pre-release (listed, never offered by the check)
        // the mirror that answered (RunnerSpec::sourceLabel of that home) when the runner's own forge
        // did not; empty: its own forge
        QString from;

        // The version a card shows: the tag, or "commit 1a2b3c4". Empty when there is nothing to
        // install (a release without an asset we know how to take, no commits).
        QString version() const;
        // A release is verified by its published SHA-256 digest, a commit by its id itself.
        bool verified() const;
        // True when this replaces what is installed. Releases compare by version; a commit only says
        // "not the one installed", because commit ids have no order.
        bool isNewerThan(const QString& installed) const;
    };

    explicit RunnerUpdate(QObject* parent = nullptr);

    // The REST root of the spec's forge: <forge>/api/v1 for a Gitea or Forgejo, else XSEMU_GITHUB_API,
    // else https://api.github.com. Read when a pass starts, so a test can point it at its own server.
    static QUrl apiBase(const RunnerSpec& spec);
    // True when candidate names a newer version than installed: semver order when both parse
    // ("v0.2.1" above "v0.2.0", and a release above its own pre-releases), else numeric components
    // ("v2026.11.28.03" above "v2026.11.27.09"). Equal or incomparable is not newer, so a check can
    // never offer a downgrade.
    static bool isNewerTag(const QString& candidate, const QString& installed);

    QString cachePath() const;
    // Read the cache; the constructor does this too. Emits nothing.
    void load();
    // One pass over these runners, one request each. False when a pass is already running or there is
    // nothing to ask. finished() follows the last answer.
    bool check(const QList<const RunnerSpec*>& runners);
    bool checking() const { return m_outstanding > 0; }
    QDateTime checkedAt() const { return m_checkedAt; } // the last clean pass, not a failed one
    bool failed() const { return !m_quietError.isEmpty(); } // the last pass could not ask everyone
    QString quietError() const { return m_quietError; }
    Entry entry(const QString& id) const { return m_entries.value(id); }

    // The version picker's list, newest first: the recent releases of a release runner, or the recent
    // tags and commits of a source build. Empty until fetchVersions() ran for it.
    QList<Entry> versions(const QString& id) const { return m_versions.value(id); }
    bool versionsFetched(const QString& id) const { return m_versionsAt.contains(id); }
    QDateTime versionsFetchedAt(const QString& id) const { return m_versionsAt.value(id); }
    QString versionsError(const QString& id) const { return m_versionsError.value(id); }
    bool versionsFetching(const QString& id) const { return m_fetches.contains(id); }
    // Ask its forge for that list: one request for a release runner, two for a source build (tags and
    // commits). False when one for this runner is running, it has no repository on a forge, or a
    // screenshot fixture is showing instead. versionsChanged(id) follows.
    bool fetchVersions(const RunnerSpec& spec);

    // Screenshot fixtures: show these results (and this time) as if a pass had just finished, until
    // the next real pass. Nothing is fetched or written.
    void simulateForScreenshot(const QHash<QString, Entry>& entries, const QDateTime& checkedAt, const QString& quietError = {},
                               const QHash<QString, QList<Entry>>& versions = {});

signals:
    void changed();
    // One pass ended. ok is false when a request was refused or failed; error says why, quietly.
    void finished(bool ok, const QString& error);
    // The version list of this runner was fetched, or the fetch failed and the previous one is kept.
    void versionsChanged(const QString& id);

private:
    struct Pending {
        QString id;
        RunnerSpec spec;
        int home = 0;            // which of spec.homes() is asked
        bool allNotFound = true; // every home asked so far answered 404: no releases, not a failure
        QString firstError;      // the first refusal that was not a 404
    };
    enum class ListKind { Releases, Tags, Commits };
    struct ListFetch {
        RunnerSpec spec;
        int home = 0; // which of spec.homes() is asked; the lists of one answer come from one home
        QString firstError;
        bool answeredEmpty = false; // a home listed no releases, so a later failure is not the answer
        int outstanding = 0;
        bool failed = false;
        QString error;
        QList<Entry> releases;
        QList<Entry> tags;
        QList<Entry> commits;
    };
    void ask(const Pending& pending);
    // Ask the next home that has a repository on a forge; false when none is left.
    bool askNext(Pending pending);
    void answer(QNetworkReply* reply, Pending pending);
    void finishPass();
    void askLists(const QString& id);
    void askList(const RunnerSpec& at, const QString& id, ListKind kind);
    void answerList(QNetworkReply* reply, const QString& id, ListKind kind);
    void finishList(const QString& id);
    void save() const;

    QNetworkAccessManager* m_net = nullptr;
    QHash<QString, Entry> m_entries;
    QHash<QString, QList<Entry>> m_versions;
    QHash<QString, QDateTime> m_versionsAt;
    QHash<QString, QString> m_versionsError;
    QHash<QString, ListFetch> m_fetches;
    int m_outstanding = 0;
    bool m_anyFailed = false;
    QString m_firstError;
    QDateTime m_checkedAt;
    QString m_quietError;
    bool m_simulated = false;
};
