// Menu bar icon for macrdp (`macrdp-server --menu-bar`, its own login agent, so
// it still works when the server doesn't): shows the connected clients, ends
// one, restarts the server, opens the log.

#import <AppKit/AppKit.h>
#include <sys/socket.h>
#include <sys/un.h>

static NSString *const kServerLabel = @"com.macrdp.server";

// Sends one command to the server's control socket (see control.rs). Returns
// the reply, or nil if the server doesn't answer.
static NSString *controlRequest(NSString *socketPath, NSString *command) {
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    if (socketPath.length == 0 || socketPath.length >= sizeof(addr.sun_path)) return nil;
    strlcpy(addr.sun_path, socketPath.fileSystemRepresentation, sizeof(addr.sun_path));
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return nil;
    // Never hang the menu on a server that stopped answering
    struct timeval timeout = {.tv_sec = 2};
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout));
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout));

    NSMutableData *reply = nil;
    NSData *request = [[command stringByAppendingString:@"\n"] dataUsingEncoding:NSUTF8StringEncoding];
    if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) == 0
        && write(fd, request.bytes, request.length) == (ssize_t)request.length) {
        reply = [NSMutableData data];
        char buf[1024];
        ssize_t n;
        while ((n = read(fd, buf, sizeof(buf))) > 0) [reply appendBytes:buf length:(NSUInteger)n];
        if (n < 0) reply = nil;
    }
    close(fd);
    return reply ? [[NSString alloc] initWithData:reply encoding:NSUTF8StringEncoding] : nil;
}

static NSString *durationText(long long secs) {
    if (secs < 60) return @"just now";
    if (secs < 3600) return [NSString stringWithFormat:@"%lld min", secs / 60];
    return [NSString stringWithFormat:@"%lld h %lld min", secs / 3600, secs % 3600 / 60];
}

@interface MacrdpMenu : NSObject <NSMenuDelegate>
@property(strong) NSStatusItem *item;
@property(copy) NSString *socketPath;
@end

@implementation MacrdpMenu

- (NSMenuItem *)add:(NSString *)title action:(SEL)action to:(NSMenu *)menu {
    NSMenuItem *item = [menu addItemWithTitle:title action:action keyEquivalent:@""];
    item.target = self;
    item.enabled = action != nil; // a nil action is a label
    return item;
}

// Rebuilt each time the menu opens, so it always shows the current clients
- (void)menuNeedsUpdate:(NSMenu *)menu {
    [menu removeAllItems];
    NSString *version = [NSBundle.mainBundle objectForInfoDictionaryKey:@"CFBundleShortVersionString"] ?: @"";
    NSString *clients = controlRequest(self.socketPath, @"list");
    [self add:[NSString stringWithFormat:@"macrdp %@ — %@", version, clients ? @"running" : @"not responding"]
        action:nil to:menu];
    [menu addItem:NSMenuItem.separatorItem];

    NSUInteger count = 0;
    for (NSString *line in [clients componentsSeparatedByString:@"\n"]) {
        // id, address, seconds connected, desktop size, 1 if this client set that size
        NSArray<NSString *> *f = [line componentsSeparatedByString:@"\t"];
        if (f.count < 5) continue;
        NSString *title = [NSString stringWithFormat:@"Disconnect %@  (%@%@, %@)", f[1],
                           [f[3] stringByReplacingOccurrencesOfString:@"x" withString:@"×"],
                           [f[4] isEqualToString:@"1"] ? @" — its size" : @"",
                           durationText(f[2].longLongValue)];
        [self add:title action:@selector(disconnect:) to:menu].representedObject = f[0];
        count++;
    }
    if (count == 0) [self add:(clients ? @"No clients connected" : @"Client list unavailable") action:nil to:menu];

    [menu addItem:NSMenuItem.separatorItem];
    [self add:(count ? @"Restart macrdp (disconnects clients)" : @"Restart macrdp") action:@selector(restart:) to:menu];
    [self add:@"Open Log" action:@selector(openLog:) to:menu];
}

- (void)disconnect:(NSMenuItem *)sender {
    controlRequest(self.socketPath, [@"disconnect " stringByAppendingString:sender.representedObject]);
}

- (void)restart:(id)sender {
    NSString *target = [NSString stringWithFormat:@"gui/%u/%@", getuid(), kServerLabel];
    NSError *error = nil;
    [NSTask launchedTaskWithExecutableURL:[NSURL fileURLWithPath:@"/bin/launchctl"]
                                arguments:@[@"kickstart", @"-k", target]
                                    error:&error
                       terminationHandler:nil];
    if (error) NSLog(@"macrdp menu: restart failed: %@", error);
}

- (void)openLog:(id)sender {
    NSString *log = [NSHomeDirectory() stringByAppendingPathComponent:@"Library/Logs/macrdp/macrdp.log"];
    [NSWorkspace.sharedWorkspace openURL:[NSURL fileURLWithPath:log]];
}

@end

// Runs the menu bar icon; never returns. Call on the main thread.
void macrdp_menubar_run(const char *socket_path) {
    @autoreleasepool {
        NSApplication *app = NSApplication.sharedApplication;
        app.activationPolicy = NSApplicationActivationPolicyAccessory;

        MacrdpMenu *controller = [MacrdpMenu new];
        controller.socketPath = socket_path ? @(socket_path) : @"";
        controller.item = [NSStatusBar.systemStatusBar statusItemWithLength:NSVariableStatusItemLength];
        NSImage *icon = [NSImage imageWithSystemSymbolName:@"display" accessibilityDescription:@"macrdp"];
        icon.template = YES;
        controller.item.button.image = icon;
        if (!icon) controller.item.button.title = @"RDP";
        controller.item.button.toolTip = @"macrdp";
        NSMenu *menu = [NSMenu new];
        menu.autoenablesItems = NO;
        menu.delegate = controller;
        controller.item.menu = menu;

        [app run];
    }
    exit(0);
}
