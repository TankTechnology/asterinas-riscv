// SPDX-License-Identifier: MPL-2.0
// Read selection state only in the disposable PCManFM process.
#include <fm-standard-view.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

// Reading libfm's cached file list alone can misidentify the row immediately
// after a deletion. Query the widget, then resolve the index in its model.
static char *live_path(GtkWidget *focus, GtkTreeModel *model, int rows, const char **source)
{
    GtkTreeSelection *tree = NULL;
    AtkSelection *icons = NULL;
    if (GTK_IS_TREE_VIEW(focus)) {
        *source = "tree";
        tree = gtk_tree_view_get_selection(GTK_TREE_VIEW(focus));
    } else {
        AtkObject *object = gtk_widget_get_accessible(focus);
        if (!ATK_IS_SELECTION(object))
            return NULL;
        *source = "atk";
        icons = ATK_SELECTION(object);
    }
    for (int i = 0; i < rows; ++i) {
        GtkTreeIter iter;
        FmFileInfo *info = NULL;
        if (!gtk_tree_model_iter_nth_child(model, &iter, NULL, i))
            return NULL;
        if (tree ? !gtk_tree_selection_iter_is_selected(tree, &iter)
                 : !atk_selection_is_child_selected(icons, i))
            continue;
        gtk_tree_model_get(model, &iter, FM_FOLDER_MODEL_COL_INFO, &info, -1);
        if (info)
            return fm_path_to_str(fm_file_info_get_path(info));
    }
    return NULL;
}

static void report(GtkWidget *focus, FmFolderView *folder, const char *root)
{
    FmPath *path = fm_folder_view_get_cwd(folder);
    FmFolderModel *model = fm_folder_view_get_model(folder);
    if (!path || !model)
        return;
    char *cwd = fm_path_to_str(path);
    if (!g_str_has_prefix(cwd, root) || (cwd[strlen(root)] && cwd[strlen(root)] != '/')) {
        g_free(cwd);
        return;
    }
    int rows = gtk_tree_model_iter_n_children(GTK_TREE_MODEL(model), NULL);
    int count = fm_folder_view_get_n_selected_files(folder);
    const char *source = "libfm";
    char *selected = count == 1 ? live_path(focus, GTK_TREE_MODEL(model), rows, &source) : NULL;
    FmPathList *items = fm_folder_view_dup_selected_file_paths(folder);
    FmPath *first = items ? fm_path_list_peek_head(items) : NULL;
    char *cached = first ? fm_path_to_str(first) : NULL;
    // Some GTK builds have no accessibility interface for the icon view.
    // Report the public libfm selection and its provenance explicitly.
    if (count == 1 && !strcmp(source, "libfm") && cached &&
        fm_path_list_get_length(items) == 1)
        selected = g_strdup(cached);
    int mode = fm_standard_view_get_mode(FM_STANDARD_VIEW(folder));
    printf("VIEW\t%ld\t%" G_GINT64_FORMAT "\t%s\t%s\t%s\t%d\t%s\t%d\t%s\t%d\t%s\n",
           (long)getpid(), g_get_monotonic_time(), fm_standard_view_mode_to_str(mode),
           G_OBJECT_TYPE_NAME(focus), cwd, count, selected ? selected : "", rows,
           cached ? cached : "", gtk_widget_has_focus(focus), source);
    fflush(stdout);
    g_free(cached);
    g_free(selected);
    if (items)
        fm_path_list_unref(items);
    g_free(cwd);
}

static gboolean sample(gpointer data)
{
    GList *windows = gtk_window_list_toplevels();
    for (GList *item = windows; item; item = item->next) {
        GtkWindow *window = GTK_WINDOW(item->data);
        if (!gtk_window_is_active(window))
            continue;
        GtkWidget *focus = gtk_window_get_focus(window);
        if (!focus)
            continue;
        GtkWidget *view = gtk_widget_get_ancestor(focus, FM_STANDARD_VIEW_TYPE);
        if (view)
            report(focus, FM_FOLDER_VIEW(view), data);
    }
    g_list_free(windows);
    return G_SOURCE_CONTINUE;
}

G_MODULE_EXPORT void gtk_module_init(gint *argc, gchar ***argv)
{
    const char *root = g_getenv("MEGREZ_TEST_TREE");
    if (!root || !g_str_has_prefix(root, "/tmp/mg-fm-") || getuid() != 1000)
        return;
    g_timeout_add(20, sample, g_strdup(root));
}
