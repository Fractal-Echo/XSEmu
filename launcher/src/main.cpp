#include "app/DevLever.h"
#include "app/Services.h"
#include "shell/MainWindow.h"
#include "theme/Theme.h"
#include "widgets/SmoothScroll.h"
#include "widgets/Icon.h"

#include <QApplication>
#include <QTextStream>
#include <QTimer>

int main(int argc, char** argv)
{
    // The game host is a native widget; its siblings stay alien so only the host gets a window.
    QApplication::setAttribute(Qt::AA_DontCreateNativeWidgetSiblings);
    QApplication app(argc, argv);
    QApplication::setApplicationName(QStringLiteral("XSEmuLauncher"));
    QApplication::setOrganizationName(QStringLiteral("XSEmu"));
    QApplication::setApplicationDisplayName(QStringLiteral("XSEmu Launcher"));
    QApplication::setApplicationVersion(QStringLiteral(XSEMU_VERSION));

#ifdef XSEMU_DEV_TOOLS
    DevLever::Options lever;
    QString leverError;
    const bool useLever = DevLever::parse(QApplication::arguments(), &lever, &leverError);
    if (!leverError.isEmpty()) {
        QTextStream(stderr) << leverError << Qt::endl;
        return 2;
    }
    if (lever.listStates) {
        QTextStream(stdout) << DevLever::states().join(QLatin1Char('\n')) << Qt::endl;
        return 0;
    }
    if (useLever && !DevLever::prepare(lever, &leverError)) {
        QTextStream(stderr) << leverError << Qt::endl;
        return 2;
    }
#endif

    Theme::instance().install(app);
    SmoothScroll::install(app);
    QApplication::setWindowIcon(Icon::appIcon());
    Services services;
    MainWindow window(services);

#ifdef XSEMU_DEV_TOOLS
    if (useLever) {
        DevLever::apply(lever, services, window);
        return QApplication::exec();
    }
#endif

    // A test lever for the released build, off unless XSEMU_UPDATE_TEST names one. It is what lets the
    // release's self-update be tested on a machine nobody is clicking at.
    const QString testLever = qEnvironmentVariable("XSEMU_UPDATE_TEST");
    services.updates.armTestLever(testLever);

    window.resize(Metrics::WindowWidth, 800);
    window.show();

    // The update check runs a few seconds in, so the library is usable at once, and nothing is ever
    // installed without the user asking for it. The test lever checks whether or not the user's
    // settings ask for checks: the point of the lever is to run the whole path in a scratch folder
    // with a settings file it wrote itself.
    if (testLever == QLatin1String("install")
        || (services.settings.checkForUpdates() && services.settings.firstLaunchDone()))
        QTimer::singleShot(6000, &services.updates, [&services] { services.updates.check(false); });
    // The runner list from main (runners/catalog.json), once per start: a runner added there or a pin
    // moved there reaches this launcher without a release of it. The saved or built-in list is in use
    // until the answer comes, and stays when there is none.
    if (services.settings.checkForUpdates())
        services.runners.refreshCatalog();
    // What a source build needs from this PC, asked at start so the Runners page can say so before
    // anyone starts a download (its Check again asks it again). Runs off the UI thread; a --version
    // per tool is the whole cost.
    {
        QStringList tools;
        for (const RunnerSpec* runner : services.runners.specs()) {
            for (const QString& tool : runner->requiredTools()) {
                if (!tools.contains(tool))
                    tools << tool;
            }
        }
        services.toolchains.check(tools);
    }
    // Each installed runner's own repository, once per start, so the Runners page can offer what its
    // author published since. One request per installed runner, cached; nothing is installed by it.
    if (services.settings.checkForUpdates() && services.settings.firstLaunchDone())
        QTimer::singleShot(8000, &services.runners, [&services] { services.runners.checkForUpdates(); });
    // The launcher's files are staged and its updater script runs: quit so it can replace them.
    QObject::connect(&services.updates, &UpdateService::launcherUpdateReady, &app, &QCoreApplication::quit);
    return QApplication::exec();
}
