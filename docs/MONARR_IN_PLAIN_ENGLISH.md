# Monarr in plain English

Imagine Monarr is a librarian who looks after your shows, movies, music and books. You ask for an episode. The librarian finds it, puts it on the right shelf and tells you when it’s ready. I worked on what happens when something goes wrong along the way.

Suppose the lights go out just as the librarian throws away an extra copy. The notebook still says “throw away the extra copy.” What if someone has put a different file in the same spot?

Monarr now checks the shelves first. It remembers which two files you reviewed, where they lived and what was inside them. If the original disappeared and the right replacement survived, Monarr can fix the notebook. It never repeats the deletion to find out what happened. If a drive is missing, it protects both files and explains what to check. If the notebook is too damaged to identify the pair, duplicate removal pauses. Privacy mode hides paths during that check.

I also made Monarr easier to use. Setup asks what you want to do. If you only want to watch movies you already own, you can skip setting up a downloader. When thirty downloads need attention because one app stopped answering, Home shows one problem you can open.

Search tells you whether anyone actually answered. Adding a show, asking Monarr to follow it and downloading something immediately have separate choices. When Seerr asks for one network, Monarr now requests only shows on that network. Blocking a movie collection no longer risks blocking an unrelated movie with the same number.

Imagine picking twelve shows, then filtering until you can see only one. Changing that one leaves the hidden eleven alone. If someone changes the library while you’re deciding, Monarr asks you to review again. In a practice library with 10,000 titles, one click updated 9,999 of them together. The last one was already correct.

A separate 10,000-title example used about 76% less catalog data to open the library. Monarr loads sixty detailed cards first. You can still search the whole list.

Behind the scenes, settings save together. One slow app can wait while another finishes bringing in your episode. If a service says it’s temporarily too busy, Monarr remembers when to retry. If the message might already have arrived, it holds off to avoid sending it twice.

When you close a book or stop a video, Monarr saves your place. Reopen it to continue where you left off, or choose **Start over** to go back to the beginning.

I fixed how Monarr counts downloaded pieces. Two files could both look half finished when one is complete and the other is empty. Now you can see the difference and rebuild verified pieces without overwriting another file.

I committed everything to local `main`, including Swarm, and practiced upgrading and rolling back with disposable data. Swarm stayed off during that rehearsal. Nothing went live. The next measure of success is whether a newcomer can predict what each button will do before pressing it.
