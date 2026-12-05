#include <stdio.h>
#include <string.h>
#include <termios.h>
#include <unistd.h>

static int backend(char **paths, char **headers)
{
    const char *actions[] = {"first\n", "second\n", "third\n"};
    FILE *rollouts[] = {NULL, NULL, NULL};
    char line[128];
    while (fgets(line, sizeof line, stdin)) {
        if (strcmp(line, "update\n") == 0 && rollouts[0]) {
            if (fputc('\n', rollouts[0]) == EOF || fflush(rollouts[0]) == EOF)
                return 1;
        } else if (strcmp(line, "close-third\n") == 0 && rollouts[2]) {
            if (fclose(rollouts[2]) == EOF)
                return 1;
            rollouts[2] = NULL;
        } else {
            size_t i = 0;
            while (i < sizeof actions / sizeof *actions && strcmp(line, actions[i]) != 0)
                ++i;
            if (i == sizeof actions / sizeof *actions || rollouts[i])
                return 1;
            rollouts[i] = fopen(paths[i], "a");
            if (!rollouts[i] || fputs(headers[i], rollouts[i]) == EOF || fflush(rollouts[i]) == EOF)
                return 1;
        }
        fputs(line, stdout);
    }
    return ferror(stdin) ? 1 : 0;
}

int main(int argc, char **argv)
{
    if (setvbuf(stdout, NULL, _IOLBF, 0) != 0)
        return 1;
    if (argc == 8 && strcmp(argv[1], "--backend") == 0)
        return backend(argv + 2, argv + 5);
    if (argc == 2 && strcmp(argv[1], "resume") == 0) {
        puts("codex resume got 0 arguments");
        return 0;
    }
    const char *id = NULL;
    if (argc == 4 && strcmp(argv[1], "resume") == 0 && strcmp(argv[2], "--model") == 0) {
        printf("codex resume picker --model %s\n", argv[3]);
        return 0;
    }
    if (argc == 5 && strcmp(argv[1], "resume") == 0 && strcmp(argv[2], "--model") == 0)
        id = argv[4];
    else if (argc == 3 && strcmp(argv[1], "resume") == 0)
        id = argv[2];
    else if (argc != 1)
        return 1;

    struct termios mode;
    if (tcgetattr(STDIN_FILENO, &mode) == -1)
        return 1;
    mode.c_lflag &= ~(ICANON | ECHO);
    mode.c_cc[VMIN] = 1;
    mode.c_cc[VTIME] = 0;
    if (tcsetattr(STDIN_FILENO, TCSANOW, &mode) == -1)
        return 1;

    if (id)
        printf("resuming %s\n", id);
    puts("codex ready");
    FILE *rollout = NULL;
    char line[128];
    while (fgets(line, sizeof line, stdin)) {
        if (strcmp(line, "quit\n") == 0)
            return 0;
        if (strcmp(line, "output\n") == 0) {
            FILE *gate = fopen("codex-output-gate", "r");
            if (!gate)
                return 1;
            int ready = fgetc(gate);
            if (fclose(gate) == EOF || ready == EOF || puts("pending shutdown output") == EOF)
                return 1;
            continue;
        }
        if (strcmp(line, "mark\n") == 0) {
            FILE *marker = fopen("codex-marker", "w");
            if (!marker || fputs("1", marker) == EOF || fclose(marker) == EOF)
                return 1;
            continue;
        }
        if (strncmp(line, "title ", 6) == 0) {
            char *title = line + 6;
            title[strcspn(title, "\n")] = '\0';
            printf("\033]0;%s\007", title);
            if (fflush(stdout) == EOF)
                return 1;
            continue;
        }
        if (strncmp(line, "open ", 5) == 0) {
            char *path = line + 5;
            path[strcspn(path, "\n")] = '\0';
            if (rollout && fclose(rollout) == EOF)
                return 1;
            rollout = fopen(path, "a");
            if (!rollout)
                return 1;
            printf("%s opened\n", path);
            continue;
        }
        if (strcmp(line, "canonical\n") == 0) {
            mode.c_lflag |= ICANON;
            if (tcsetattr(STDIN_FILENO, TCSANOW, &mode) == -1)
                return 1;
            puts("canonical mode");
            continue;
        }
        puts(strcmp(line, "\033[D\n") == 0 ? "cursor received" : "initial input received");
    }
    return ferror(stdin) ? 1 : 0;
}
