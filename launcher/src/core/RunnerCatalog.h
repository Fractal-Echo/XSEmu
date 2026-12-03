#pragma once

#include "Runner.h"

#include <QByteArray>
#include <QDateTime>
#include <QList>
#include <QObject>
#include <QString>
#include <QStringList>
#include <QUrl>

class QNetworkAccessManager;
class QNetworkReply;
class QTimer;

// The curated runner list, as runners/catalog.json in this repository writes it (the rules are
// runners/catalog.schema.json). The launcher reads it from main at start and on the Runners page's
// Refresh, keeps the last copy it could use in <launcher data>\runner-catalog.json, and falls back to
// the copy built into it (the same file, embedded at build time) when it has never fetched one.
//
// A document is used whole or not at all: one that is not JSON, names a schemaVersion this launcher
// does not read, or has no entry it can use changes nothing. Inside a usable one, an entry that breaks
// a rule is left out and named in skipped; the rest are used, and a runner whose entry was left out
// keeps the entry it had (the list in use, or the built-in one at start), so a catalog written for a
// newer launcher never takes away a runner this one has. A runner is downloaded and run, so every
// download and clone URL must be https, every pin a full SHA-256 or commit id, and every path the
// launcher writes or reads for it inside the runner's own folders.
//
//   const RunnerCatalog c = RunnerCatalog::parse(bytes);
//   if (c.usable()) Runners::useCatalog(c, RunnerCatalog::Source::Fetched, QDateTime::currentDateTimeUtc());
enum class RunnerCatalogSource { BuiltIn, Cache, Fetched };

namespace Runners {
// Where the list curated() returns came from.
struct CatalogState {
    RunnerCatalogSource source = RunnerCatalogSource::BuiltIn;
    QDateTime at;        // when the cache or the fetch was written; invalid for the built-in copy
    QStringList skipped; // entries of that document left out, with why
    QString problem;     // a saved copy that could not be used at start, and why; empty: none
};
}

struct RunnerCatalog {
    static constexpr int kSchemaVersion = 1;
    using Source = RunnerCatalogSource;

    QList<RunnerSpec> runners;
    QStringList skipped;    // one line per entry left out: "<id>: <why>"
    QStringList skippedIds; // the ids of those entries, when they had one
    QStringList order;      // every entry's id in the document's order, left-out ones included
    QString error;       // why none of the document can be used; empty when it can
    bool usable() const { return error.isEmpty(); }

    static RunnerCatalog parse(const QByteArray& json);
    static QByteArray builtIn(); // runners/catalog.json as this launcher was built with it
    // The runners in document order, each left-out entry replaced by the spec `previous` has for its id.
    QList<RunnerSpec> withFallback(const QList<RunnerSpec>& previous) const;
    // The catalog a start uses: the saved copy (cachePath) when it is usable and was saved by a launcher
    // with this built-in list, else the built-in one (a newer launcher's list wins over an older saved
    // copy until the next fetch). Fills in where it came from, and the document it read.
    static RunnerCatalog atStart(Runners::CatalogState* state, QByteArray* document);
    static QString cachePath();  // <launcher data>\runner-catalog.json
    // Write a fetched document as the saved copy, with the built-in list it was saved under; false
    // when it could not be written whole.
    static bool save(const QByteArray& document);
    // raw.githubusercontent.com's copy of runners/catalog.json on main
    static QUrl defaultUrl();
    // Why the launcher will not fetch a catalog from this URL (empty when it will): https only, or plain
    // http to this PC itself, which is how the tests serve one. Every redirect is held to it too.
    static QString urlProblem(const QUrl& url);
};

namespace Runners {

const CatalogState& catalogState();
// Make this catalog the list curated() and find() answer from, a left-out entry keeping the spec the list
// in use has for it. Returns the ids whose entry may have changed: every id of the old list and the new.
// The old list stays in memory, so a RunnerSpec pointer taken from it stays valid. UI thread only, like
// every reader of the list.
QStringList useCatalog(const RunnerCatalog& catalog, RunnerCatalog::Source source, const QDateTime& at);

}

// One fetch of the catalog at a time. A usable answer is written to the cache and made the list in use
// (Runners::useCatalog) before finished(true, ids) says which runners to show again; anything else
// keeps the list as it is and leaves the reason in error(), something to say quietly.
class RunnerCatalogFetch : public QObject {
    Q_OBJECT
public:
    explicit RunnerCatalogFetch(QObject* parent = nullptr);
    // False when a fetch is running, or the URL is refused (error() says why, and finished follows).
    bool fetch(const QUrl& url);
    bool fetching() const { return m_reply != nullptr; }
    QString error() const { return m_error; } // the last fetch's problem; empty after a clean one
    // The last fetch got a document it would not use (not JSON, a schemaVersion it does not read): a
    // problem with the list itself, worth showing, where a network failure is only said quietly.
    bool rejected() const { return m_rejected; }

signals:
    void started();
    void finished(bool ok, const QStringList& changedIds);

private:
    void answer();
    void fail(const QString& why, bool rejected = false);

    QNetworkAccessManager* m_net = nullptr;
    QTimer* m_deadline = nullptr;
    QString m_abortReason; // why this side cut the fetch short
    QNetworkReply* m_reply = nullptr;
    QString m_error;
    bool m_rejected = false;
};
