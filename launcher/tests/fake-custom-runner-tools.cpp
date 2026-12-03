#include <QCoreApplication>
#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QTextStream>

int main(int argc, char** argv)
{
    QCoreApplication app(argc, argv);
    const auto args = app.arguments().mid(1);
    if (QFileInfo(app.applicationFilePath()).completeBaseName() == QLatin1String("git")) {
        if (args.contains(QStringLiteral("init")))
            return QDir().mkdir(QStringLiteral(".git")) ? 0 : 1;
        if (args.value(0) == QLatin1String("fetch"))
            return args.contains(QStringLiteral("https://github.com/fixture/victory.git")) && args.last() == QString(40, QLatin1Char('a')) ? 0 : 1;
        if (args.value(0) == QLatin1String("rev-parse")) {
            if (args.last().contains(QLatin1Char('{')))
                return 1;
            QTextStream(stdout) << QString(40, args.last().endsWith(QLatin1String(":")) ? QLatin1Char('b') : QLatin1Char('a')) << Qt::endl;
            return 0;
        }
        return args.value(0) == QLatin1String("clean") || (args.value(0) == QLatin1String("checkout") && args.last() == QString(40, QLatin1Char('a'))) ? 0 : 1;
    }
    // A Victory pre-cache the launcher drives (shaders, then warm): the shaders step reports
    // nothing waiting, and warm reports what it built, so tests can tell an incremental pass
    // with no work from a full one that rebuilds every pipeline.
    if (args.value(0) == QLatin1String("shaders")) {
        QTextStream(stdout) << QStringLiteral("0 shaders in the cache, 0 do not translate, 0 s\n");
        return 0;
    }
    if (args.value(0) == QLatin1String("warm")) {
        // A fresh used-pipeline list holds nothing; --again rebuilds everything instead.
        if (args.contains(QStringLiteral("--again"))) {
            QTextStream(stdout) << QStringLiteral("10 pipelines known, 0 made before (none), 0 bad; 10 to make, 1 processes\n");
            QTextStream(stdout) << QStringLiteral("10 made in 0 s (0 have no host pipeline, 0 ended their process); ms each: 0.1, p90 0.1, p99 0.1, most 0 s, sum 0.0 s\n");
        } else {
            QTextStream(stdout) << QStringLiteral("0 pipelines known, 0 made before (none), 0 bad; 0 to make, 1 processes\n");
        }
        return 0;
    }
    if (args.value(0) == QLatin1String("get-d3d12")) {
        // The launcher runs this to provision the runtime into a fresh install: drop the
        // stand-in where it looks for it, the way a successful fetch would leave it.
        if (!QDir().mkpath(QStringLiteral("D3D12")))
            return 1;
        QFile runtime(QStringLiteral("D3D12/D3D12Core.dll"));
        return runtime.open(QIODevice::WriteOnly | QIODevice::Truncate) && runtime.write("fake") == 4 ? 0 : 1;
    }
    if (args.value(0) != QLatin1String("build") || !args.contains(QStringLiteral("--locked")))
        return 1;
    const int target = args.indexOf(QStringLiteral("--target-dir"));
    if (target < 0 || QDir::cleanPath(QDir::fromNativeSeparators(args.value(target + 1))) != QDir::cleanPath(QDir::fromNativeSeparators(qEnvironmentVariable("CARGO_TARGET_DIR"))))
        return 1;
    const QString dir = QDir(args.value(target + 1)).filePath(QStringLiteral("x86_64-pc-windows-msvc/release"));
    if (!QDir().mkpath(dir))
        return 1;
    const int bin = args.indexOf(QStringLiteral("--bin"));
    const QString exe = QDir(dir).filePath((bin < 0 ? QStringLiteral("victory") : args.value(bin + 1)) + QStringLiteral(".exe"));
#ifdef Q_OS_WIN
    return QFile::copy(app.applicationFilePath(), exe) ? 0 : 1;
#else
    QByteArray bytes(90, '\0');
    bytes.replace(0, 2, "MZ");
    bytes[60] = 64;
    bytes.replace(64, 6, QByteArray("PE\0\0\x64\x86", 6));
    bytes[86] = 2;
    bytes[88] = 0x0b;
    bytes[89] = 2;
    QFile file(exe);
    return file.open(QIODevice::WriteOnly) && file.write(bytes) == bytes.size() ? 0 : 1;
#endif
}
