// The runner catalog (runners/catalog.json): what a document must hold to be used, which entries are
// left out and why, the saved copy and the built-in fallback, and a fetch replacing the list in use.

#include "AppSettings.h"
#include "Paths.h"
#include "Runner.h"
#include "RunnerCatalog.h"
#include "RunnerManager.h"

#include <QDir>
#include <QFile>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QSignalSpy>
#include <QTcpServer>
#include <QTcpSocket>
#include <QTemporaryDir>
#include <QTest>

namespace {

// Serves one body at any path, with this status, over plain http on 127.0.0.1.
class FakeServer : public QObject {
public:
    FakeServer()
    {
        m_server.listen(QHostAddress::LocalHost);
        connect(&m_server, &QTcpServer::newConnection, this, [this] {
            while (QTcpSocket* socket = m_server.nextPendingConnection()) {
                connect(socket, &QTcpSocket::readyRead, socket, [this, socket] {
                    m_buffer += socket->readAll();
                    if (!m_buffer.contains("\r\n\r\n"))
                        return;
                    m_buffer.clear();
                    ++requests;
                    socket->write("HTTP/1.1 " + QByteArray::number(status) + " X\r\nContent-Type: application/json\r\nContent-Length: "
                                  + QByteArray::number(body.size()) + "\r\nConnection: close\r\n\r\n" + body);
                    socket->disconnectFromHost();
                });
                connect(socket, &QTcpSocket::disconnected, socket, &QObject::deleteLater);
            }
        });
    }
    QUrl url() const { return QUrl(QStringLiteral("http://127.0.0.1:%1/runners/catalog.json").arg(m_server.serverPort())); }

    int status = 200;
    QByteArray body;
    int requests = 0;

private:
    QTcpServer m_server;
    QByteArray m_buffer;
};

QByteArray readFile(const QString& path)
{
    QFile f(path);
    return f.open(QIODevice::ReadOnly) ? f.readAll() : QByteArray();
}

void writeFile(const QString& path, const QByteArray& bytes)
{
    QDir().mkpath(QFileInfo(path).absolutePath());
    QFile f(path);
    QVERIFY(f.open(QIODevice::WriteOnly | QIODevice::Truncate));
    f.write(bytes);
}

QJsonObject releaseRunner(const QString& id, const QString& tag = QStringLiteral("v1.0.0"))
{
    return QJsonObject{{QStringLiteral("id"), id},
                       {QStringLiteral("name"), QStringLiteral("Runner ") + id},
                       {QStringLiteral("summary"), QStringLiteral("A test runner.")},
                       {QStringLiteral("licence"), QStringLiteral("MIT")},
                       {QStringLiteral("repo"), QStringLiteral("owner/") + id},
                       {QStringLiteral("install"), QStringLiteral("release")},
                       {QStringLiteral("releaseTag"), tag},
                       {QStringLiteral("assetName"), id + QStringLiteral(".zip")},
                       {QStringLiteral("assetSha256"), QString(64, QLatin1Char('a'))},
                       {QStringLiteral("executable"), id + QStringLiteral(".exe")},
                       {QStringLiteral("environment"), QJsonArray{QStringLiteral("B_SECOND=2"), QStringLiteral("A_FIRST={runnerDir}/x=y")}}};
}

QByteArray document(const QJsonArray& runners, int schemaVersion = RunnerCatalog::kSchemaVersion)
{
    return QJsonDocument(QJsonObject{{QStringLiteral("schemaVersion"), schemaVersion}, {QStringLiteral("runners"), runners}}).toJson();
}

QJsonObject with(QJsonObject o, const QString& key, const QJsonValue& value)
{
    if (value.isUndefined())
        o.remove(key);
    else
        o.insert(key, value);
    return o;
}

}

class TestRunnerCatalog : public QObject {
    Q_OBJECT
private slots:
    void initTestCase();
    void init();
    void theBuiltInCatalogIsTheRepositoryFileWhole();
    void aDocumentOfAnotherSchemaVersionOrNotJsonIsNotUsed();
    void anEntryThatBreaksARuleIsLeftOutByName();
    void unknownFieldsAreIgnoredAndOrderIsKept();
    void aStartUsesTheSavedCopyElseTheBuiltInOne();
    void onlyHttpsOrThisPcIsFetched();
    void aFetchReplacesTheListSavesItAndPointersStayValid();
    void aRefusedOrFailedFetchKeepsTheList();
    void aPinMovedInTheCatalogIsOfferedWithoutALauncherRelease();

private:
    QTemporaryDir m_dir;
    FakeServer m_server;
};

void TestRunnerCatalog::initTestCase()
{
    QVERIFY(m_dir.isValid());
    qputenv("XSEMU_LAUNCHER_DATA", m_dir.filePath(QStringLiteral("launcher")).toUtf8());
    qputenv("XSEMU_RUNNERS_DIR", m_dir.filePath(QStringLiteral("runners")).toUtf8());
    qputenv("XCL_DATA_ROOT", m_dir.filePath(QStringLiteral("xcl")).toUtf8());
    qputenv("XSEMU_GITHUB_API", "http://127.0.0.1:9");
    qunsetenv("XSEMU_EMULATOR");
    qunsetenv("XSEMU_RUNNER_FEED");
}

void TestRunnerCatalog::init()
{
    QFile::remove(RunnerCatalog::cachePath());
    m_server.status = 200;
    m_server.body.clear();
}

void TestRunnerCatalog::theBuiltInCatalogIsTheRepositoryFileWhole()
{
    const QByteArray file = readFile(QStringLiteral(XSEMU_RUNNER_CATALOG_FILE));
    QVERIFY(!file.isEmpty());
    QCOMPARE(RunnerCatalog::builtIn(), file);
    const RunnerCatalog built = RunnerCatalog::parse(file);
    QVERIFY2(built.usable(), qPrintable(built.error));
    QVERIFY2(built.skipped.isEmpty(), qPrintable(built.skipped.join(QLatin1Char('\n'))));
    QCOMPARE(built.runners.size(), QJsonDocument::fromJson(file).object().value(QStringLiteral("runners")).toArray().size());
    for (const QString& id : {QStringLiteral("kelvaroq"), QStringLiteral("darner"), QStringLiteral("victory-dexnom"), QStringLiteral("whiplash-amd")})
        QVERIFY2(std::any_of(built.runners.begin(), built.runners.end(), [&id](const RunnerSpec& r) { return r.id == id; }), qPrintable(id));
}

void TestRunnerCatalog::aDocumentOfAnotherSchemaVersionOrNotJsonIsNotUsed()
{
    const QJsonArray one{releaseRunner(QStringLiteral("one"))};
    const RunnerCatalog newer = RunnerCatalog::parse(document(one, RunnerCatalog::kSchemaVersion + 1));
    QVERIFY(!newer.usable());
    QVERIFY2(newer.error.contains(QStringLiteral("needs a newer launcher")), qPrintable(newer.error));
    QVERIFY(newer.runners.isEmpty());
    QVERIFY(!RunnerCatalog::parse(document(one, 0)).usable());
    QVERIFY(!RunnerCatalog::parse(R"({"runners": []})").usable());
    QVERIFY(!RunnerCatalog::parse(R"({"schemaVersion": "1", "runners": []})").usable());
    QVERIFY(!RunnerCatalog::parse(R"({"schemaVersion": 1, "runners": {}})").usable());
    QVERIFY(!RunnerCatalog::parse("<html>rate limited</html>").usable());
    QVERIFY(!RunnerCatalog::parse("[]").usable());
    QVERIFY(!RunnerCatalog::parse(QByteArray()).usable());
    QVERIFY(RunnerCatalog::parse(document({})).usable());
}

void TestRunnerCatalog::anEntryThatBreaksARuleIsLeftOutByName()
{
    const QJsonObject good = releaseRunner(QStringLiteral("good"));
    const QList<QPair<QJsonObject, QString>> bad = {
        {with(releaseRunner(QStringLiteral("short-sha")), QStringLiteral("assetSha256"), QStringLiteral("abc")), QStringLiteral("assetSha256")},
        {with(releaseRunner(QStringLiteral("upper-sha")), QStringLiteral("assetSha256"), QString(64, QLatin1Char('A'))), QStringLiteral("assetSha256")},
        {with(releaseRunner(QStringLiteral("no-sha")), QStringLiteral("assetSha256"), QJsonValue::Undefined), QStringLiteral("assetSha256")},
        {with(releaseRunner(QStringLiteral("plain-http")), QStringLiteral("assetUrl"), QStringLiteral("http://example.com/{tag}/a.zip")), QStringLiteral("https")},
        {with(releaseRunner(QStringLiteral("http-forge")), QStringLiteral("forge"), QStringLiteral("http://git.example.com")), QStringLiteral("https")},
        {with(with(with(releaseRunner(QStringLiteral("http-clone")), QStringLiteral("install"), QStringLiteral("source")), QStringLiteral("commit"),
                   QString(40, QLatin1Char('b'))),
              QStringLiteral("remotes"), QJsonArray{QStringLiteral("git://example.com/a.git")}),
         QStringLiteral("https")},
        {with(releaseRunner(QStringLiteral("no-exe")), QStringLiteral("executable"), QJsonValue::Undefined), QStringLiteral("executable")},
        {with(releaseRunner(QStringLiteral("escapes")), QStringLiteral("executable"), QStringLiteral("../../evil.exe")), QStringLiteral("outside")},
        {with(releaseRunner(QStringLiteral("absolute")), QStringLiteral("executable"), QStringLiteral("C:/Windows/evil.exe")), QStringLiteral("outside")},
        {with(releaseRunner(QStringLiteral("inner-escape")), QStringLiteral("fileSha256"), QJsonObject{{QStringLiteral("../x.exe"), QString(64, QLatin1Char('c'))}}), QStringLiteral("fileSha256")},
        {with(releaseRunner(QStringLiteral("odd-install")), QStringLiteral("install"), QStringLiteral("magic")), QStringLiteral("magic")},
        {with(releaseRunner(QStringLiteral("odd-stop")), QStringLiteral("stop"), QStringLiteral("politely")), QStringLiteral("politely")},
        {with(releaseRunner(QStringLiteral("number-name")), QStringLiteral("name"), 7), QStringLiteral("name")},
        {with(releaseRunner(QStringLiteral("odd-env")), QStringLiteral("environment"), QJsonArray{QStringLiteral("NOEQUALS")}), QStringLiteral("NAME=value")},
        {with(releaseRunner(QStringLiteral("short-commit")), QStringLiteral("install"), QStringLiteral("source")), QStringLiteral("source build")},
        {with(releaseRunner(QStringLiteral("Bad Id")), QStringLiteral("id"), QStringLiteral("Bad Id")), QStringLiteral("id")},
        {with(releaseRunner(QStringLiteral("good")), QStringLiteral("name"), QStringLiteral("A second good")), QStringLiteral("taken")},
    };
    QJsonArray runners{good};
    for (const auto& [entry, why] : bad)
        runners << entry;
    runners << QStringLiteral("not an object");
    const RunnerCatalog c = RunnerCatalog::parse(document(runners));
    QVERIFY2(c.usable(), qPrintable(c.error));
    QCOMPARE(c.runners.size(), 1);
    QCOMPARE(c.runners.first().id, QStringLiteral("good"));
    QCOMPARE(c.skipped.size(), bad.size() + 1);
    for (int i = 0; i < bad.size(); ++i) {
        const QString id = bad.at(i).first.value(QStringLiteral("id")).toString();
        QVERIFY2(c.skipped.at(i).startsWith(id + QStringLiteral(": ")), qPrintable(c.skipped.at(i)));
        QVERIFY2(c.skipped.at(i).contains(bad.at(i).second), qPrintable(c.skipped.at(i)));
    }
    QVERIFY2(c.skipped.last().startsWith(QStringLiteral("entry %1: ").arg(runners.size())), qPrintable(c.skipped.last()));
}

void TestRunnerCatalog::unknownFieldsAreIgnoredAndOrderIsKept()
{
    QJsonObject entry = releaseRunner(QStringLiteral("future"));
    entry.insert(QStringLiteral("someFieldFromLater"), QJsonObject{{QStringLiteral("x"), 1}});
    entry.insert(QStringLiteral("comments"), QJsonArray{QStringLiteral("for maintainers")});
    const RunnerCatalog c = RunnerCatalog::parse(document({entry}));
    QVERIFY(c.skipped.isEmpty());
    QCOMPARE(c.runners.size(), 1);
    const RunnerSpec& r = c.runners.first();
    QCOMPARE(r.install, RunnerSpec::Install::ReleaseAsset);
    QCOMPARE(r.downloadUrl(), QStringLiteral("https://github.com/owner/future/releases/download/v1.0.0/future.zip"));
    // the file's order, and a value may hold '='
    QCOMPARE(r.environment, (QList<QPair<QString, QString>>{{QStringLiteral("B_SECOND"), QStringLiteral("2")},
                                                            {QStringLiteral("A_FIRST"), QStringLiteral("{runnerDir}/x=y")}}));
    QCOMPARE(r.stop, RunnerSpec::Stop::CloseWindow);
    QCOMPARE(r.embed, RunnerSpec::Embed::Docked);
    QCOMPARE(r.stopGraceMs, 5000);
}

void TestRunnerCatalog::aStartUsesTheSavedCopyElseTheBuiltInOne()
{
    Runners::CatalogState state;
    QByteArray read;
    // nothing saved: the built-in list
    RunnerCatalog c = RunnerCatalog::atStart(&state, &read);
    QCOMPARE(state.source, RunnerCatalog::Source::BuiltIn);
    QCOMPARE(read, RunnerCatalog::builtIn());
    QVERIFY(state.problem.isEmpty());

    // a usable saved copy wins, entries it leaves out included
    const QByteArray saved = document({releaseRunner(QStringLiteral("saved")), with(releaseRunner(QStringLiteral("broken")), QStringLiteral("assetSha256"), QStringLiteral("x"))});
    writeFile(RunnerCatalog::cachePath(), saved);
    c = RunnerCatalog::atStart(&state, &read);
    QCOMPARE(state.source, RunnerCatalog::Source::Cache);
    QVERIFY(state.at.isValid());
    QCOMPARE(read, saved);
    QCOMPARE(c.runners.size(), 1);
    QCOMPARE(c.runners.first().id, QStringLiteral("saved"));
    QCOMPARE(state.skipped.size(), 1);

    // one it cannot read (cut short, or of a newer schema): the built-in list, and why
    for (const QByteArray& unusable : {saved.left(saved.size() / 2), document({}, RunnerCatalog::kSchemaVersion + 1)}) {
        writeFile(RunnerCatalog::cachePath(), unusable);
        c = RunnerCatalog::atStart(&state, &read);
        QCOMPARE(state.source, RunnerCatalog::Source::BuiltIn);
        QCOMPARE(read, RunnerCatalog::builtIn());
        QVERIFY2(state.problem.contains(QStringLiteral("saved runner list could not be used")), qPrintable(state.problem));
        QVERIFY(c.runners.size() > 1);
    }
}

void TestRunnerCatalog::onlyHttpsOrThisPcIsFetched()
{
    QVERIFY(RunnerCatalog::urlProblem(RunnerCatalog::defaultUrl()).isEmpty());
    QCOMPARE(RunnerCatalog::defaultUrl().toString(), QStringLiteral("https://raw.githubusercontent.com/zortos293/XSEmu/main/runners/catalog.json"));
    QVERIFY(RunnerCatalog::urlProblem(QUrl(QStringLiteral("http://127.0.0.1:8080/c.json"))).isEmpty());
    QVERIFY(RunnerCatalog::urlProblem(QUrl(QStringLiteral("http://localhost/c.json"))).isEmpty());
    QVERIFY(!RunnerCatalog::urlProblem(QUrl(QStringLiteral("http://example.com/c.json"))).isEmpty());
    QVERIFY(!RunnerCatalog::urlProblem(QUrl(QStringLiteral("file:///C:/c.json"))).isEmpty());
    QVERIFY(!RunnerCatalog::urlProblem(QUrl(QStringLiteral("ftp://example.com/c.json"))).isEmpty());

    AppSettings settings(m_dir.filePath(QStringLiteral("refused.ini")));
    QCOMPARE(settings.runnerCatalogUrl(), RunnerCatalog::defaultUrl());
    settings.setRunnerCatalogUrl(QStringLiteral("http://example.com/c.json"));
    RunnerManager manager;
    manager.setSettings(&settings);
    QSignalSpy status(&manager, &RunnerManager::catalogStatusChanged);
    QVERIFY(!manager.refreshCatalog());
    QVERIFY2(manager.catalogFetch().error().contains(QStringLiteral("https")), qPrintable(manager.catalogFetch().error()));
    QCOMPARE(status.size(), 1);
}

void TestRunnerCatalog::aFetchReplacesTheListSavesItAndPointersStayValid()
{
    const RunnerSpec* before = Runners::find(QStringLiteral("kelvaroq"));
    QVERIFY(before);
    const QString beforeName = before->name;

    AppSettings settings(m_dir.filePath(QStringLiteral("fetch.ini")));
    settings.setRunnerCatalogUrl(m_server.url().toString());
    RunnerManager manager;
    manager.setSettings(&settings);
    m_server.body = document({releaseRunner(QStringLiteral("kelvaroq"), QStringLiteral("v9.0.0")), releaseRunner(QStringLiteral("brand-new")),
                              with(releaseRunner(QStringLiteral("bad")), QStringLiteral("assetUrl"), QStringLiteral("http://x/a.zip"))});
    QSignalSpy changed(&manager, &RunnerManager::catalogChanged);
    QSignalSpy done(&manager.catalogFetch(), &RunnerCatalogFetch::finished);
    QVERIFY(manager.refreshCatalog());
    QVERIFY(manager.catalogFetch().fetching());
    QVERIFY(done.wait(10000));
    QVERIFY(done.first().at(0).toBool());
    QVERIFY2(manager.catalogFetch().error().isEmpty(), qPrintable(manager.catalogFetch().error()));

    // the list in use, saved for the next start
    QCOMPARE(readFile(RunnerCatalog::cachePath()), m_server.body);
    QVERIFY(Runners::find(QStringLiteral("brand-new")));
    QVERIFY(!Runners::find(QStringLiteral("bad")));
    QVERIFY(!Runners::find(QStringLiteral("darner")));
    QCOMPARE(Runners::find(QStringLiteral("kelvaroq"))->releaseTag, QStringLiteral("v9.0.0"));
    QCOMPARE(Runners::catalogState().source, RunnerCatalog::Source::Fetched);
    QCOMPARE(Runners::catalogState().skipped.size(), 1);
    QVERIFY(Runners::catalogState().skipped.first().startsWith(QStringLiteral("bad: ")));
    // every runner of the old list and the new one is shown again, the gone ones as gone
    QStringList ids;
    for (const QList<QVariant>& args : changed)
        ids << args.first().toString();
    QVERIFY(ids.contains(QStringLiteral("brand-new")));
    QVERIFY(ids.contains(QStringLiteral("darner")));
    QVERIFY(ids.contains(QStringLiteral("kelvaroq")));
    // a pointer into the old list still reads the old entry
    QCOMPARE(before->name, beforeName);

    // the same document again: nothing to show again
    changed.clear();
    done.clear();
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    QVERIFY(done.first().at(0).toBool());
    QVERIFY(changed.isEmpty());
}

void TestRunnerCatalog::aRefusedOrFailedFetchKeepsTheList()
{
    AppSettings settings(m_dir.filePath(QStringLiteral("refuse.ini")));
    settings.setRunnerCatalogUrl(m_server.url().toString());
    RunnerManager manager;
    manager.setSettings(&settings);
    m_server.body = document({releaseRunner(QStringLiteral("kept"))});
    QSignalSpy done(&manager.catalogFetch(), &RunnerCatalogFetch::finished);
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    QVERIFY(Runners::find(QStringLiteral("kept")));
    const QByteArray saved = readFile(RunnerCatalog::cachePath());

    // a newer schema: not used, said as a problem with the list itself
    m_server.body = document({releaseRunner(QStringLiteral("future"))}, RunnerCatalog::kSchemaVersion + 1);
    done.clear();
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    QVERIFY(!done.first().at(0).toBool());
    QVERIFY(manager.catalogFetch().rejected());
    QVERIFY2(manager.catalogFetch().error().contains(QStringLiteral("newer launcher")), qPrintable(manager.catalogFetch().error()));
    QVERIFY(Runners::find(QStringLiteral("kept")));
    QVERIFY(!Runners::find(QStringLiteral("future")));
    QCOMPARE(readFile(RunnerCatalog::cachePath()), saved);

    // the server failing: kept as well, said quietly
    m_server.status = 503;
    done.clear();
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    QVERIFY(!done.first().at(0).toBool());
    QVERIFY(!manager.catalogFetch().rejected());
    QVERIFY2(manager.catalogFetch().error().contains(QStringLiteral("503")), qPrintable(manager.catalogFetch().error()));
    QVERIFY(Runners::find(QStringLiteral("kept")));
    QCOMPARE(readFile(RunnerCatalog::cachePath()), saved);
}

void TestRunnerCatalog::aPinMovedInTheCatalogIsOfferedWithoutALauncherRelease()
{
    // Whiplash has no repository to ask, so a moved pin was its only update, and a pin compiled into
    // the launcher reached players only with a launcher release. A fetched catalog moves it at once.
    AppSettings settings(m_dir.filePath(QStringLiteral("pin.ini")));
    settings.setRunnerCatalogUrl(m_server.url().toString());
    RunnerManager manager;
    manager.setSettings(&settings);
    m_server.body = document({releaseRunner(QStringLiteral("moved"), QStringLiteral("v1.0.0"))});
    QSignalSpy done(&manager.catalogFetch(), &RunnerCatalogFetch::finished);
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    const RunnerSpec* spec = manager.spec(QStringLiteral("moved"));
    QVERIFY(spec);
    writeFile(QDir(spec->installDir()).filePath(spec->executable), "installed build\n");
    writeFile(QDir(Paths::runnerDir(spec->id)).filePath(QStringLiteral("runner.json")),
              QJsonDocument(QJsonObject{{QStringLiteral("id"), spec->id}, {QStringLiteral("version"), QStringLiteral("v1.0.0")},
                                        {QStringLiteral("executable"), spec->executable}})
                  .toJson());
    QCOMPARE(manager.status(QStringLiteral("moved")).state, RunnerManager::State::Installed);

    m_server.body = document({releaseRunner(QStringLiteral("moved"), QStringLiteral("v1.1.0"))});
    done.clear();
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    const RunnerManager::Status st = manager.status(QStringLiteral("moved"));
    QCOMPARE(st.state, RunnerManager::State::UpdateAvailable);
    QCOMPARE(st.updateVersion, QStringLiteral("v1.1.0"));
    QVERIFY(!st.updateFromUpstream);
}

QTEST_GUILESS_MAIN(TestRunnerCatalog)
#include "tst_runnercatalog.moc"
