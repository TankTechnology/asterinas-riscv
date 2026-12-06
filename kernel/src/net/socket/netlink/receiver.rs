// SPDX-License-Identifier: MPL-2.0

use crate::{
    events::IoEvents,
    prelude::*,
    process::signal::Pollee,
    syscall::SocketFilterProgram,
    util::bpf::{self, SockFilter},
};

#[derive(Clone)]
pub(super) enum SocketFilter {
    Classic(Arc<Vec<SockFilter>>),
    Extended(Arc<SocketFilterProgram>),
}

impl SocketFilter {
    fn keep_len(&self, message: &[u8]) -> usize {
        match self {
            Self::Classic(filter) => {
                if matches!(bpf::run_filter(filter, message, true), Some(verdict) if verdict != 0) {
                    message.len()
                } else {
                    0
                }
            }
            Self::Extended(filter) => message.len().min(filter.filter_packet(message) as usize),
        }
    }
}

pub struct MessageReceiver<Message> {
    message_queue: Arc<Mutex<MessageQueue<Message>>>,
    pollee: Pollee,
}

pub(super) struct MessageQueue<Message> {
    messages: VecDeque<(Message, usize)>,
    filter: Option<SocketFilter>,
    total_length: usize,
    error: Option<Error>,
}

impl<Message> MessageQueue<Message> {
    /// Creates a pair of a [`MessageQueue`] and a [`MessageReceiver`].
    pub(super) fn new_pair(
        pollee: Pollee,
        filter: Option<SocketFilter>,
    ) -> (Arc<Mutex<Self>>, MessageReceiver<Message>) {
        let queue = Arc::new(Mutex::new(Self {
            messages: VecDeque::new(),
            filter,
            total_length: 0,
            error: None,
        }));
        let receiver = MessageReceiver {
            message_queue: queue.clone(),
            pollee,
        };
        (queue, receiver)
    }

    pub(super) fn set_filter(&mut self, filter: Option<SocketFilter>) {
        self.filter = filter;
    }

    /// Returns whether the message queue is empty.
    pub(super) fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Returns whether the message queue contains errors.
    ///
    /// Currently, the message queue contains errors only if the queue is full but the kernel still
    /// wants to enqueue new messages.
    pub(super) fn has_errors(&self) -> bool {
        self.error.is_some()
    }
}

/// Messages that fit into the [`MessageQueue`].
pub trait QueueableMessage {
    /// Counts and returns the length of the message.
    fn total_len(&self) -> usize;

    /// The protocol payload when socket filtering is supported.
    fn filter_bytes(&self) -> Option<&[u8]> {
        None
    }
}

impl<Message: QueueableMessage> MessageQueue<Message> {
    /// Dequeues a message if executing the closure returns `Ok((true, _))`.
    ///
    /// The closure will be executed with a reference to the message that is ready to be dequeued
    /// and the length of the message.
    ///
    /// If the queue contains errors (see [`Self::has_errors`]), the error will be cleared and
    /// returned. In this case, the closure will not be executed.
    pub(super) fn dequeue_if<F, R>(&mut self, f: F) -> Result<R>
    where
        F: FnOnce(&Message, usize) -> Result<(bool, R)>,
    {
        if let Some(error) = self.error.take() {
            return Err(error);
        }

        let Some((message, length)) = self.messages.front() else {
            return_errno_with_message!(Errno::EAGAIN, "the receive buffer is empty");
        };

        let length = *length;
        let (should_pop, result) = f(message, length)?;
        if should_pop {
            let (message, _) = self.messages.pop_front().unwrap();
            self.total_length -= message.total_len();
        }

        Ok(result)
    }

    /// Tries to enqueue a new message. Returns `false` if the buffer is full.
    #[must_use]
    fn enqueue(&mut self, message: Message, length: usize) -> bool {
        // A filtered packet retains its backing storage until dequeue.
        let charged_length = message.total_len();
        // Currently, we don't support sending netlink messages between user spaces, so only the
        // kernel can enqueue new messages. If the kernel fails to enqueue a new message, `ENOBUFS`
        // will be returned when userspace calls `recv`.
        if NETLINK_DEFAULT_BUF_SIZE - self.total_length < charged_length {
            self.error = Some(Error::with_message(
                Errno::ENOBUFS,
                "the receive buffer is full",
            ));
            return false;
        }

        self.messages.push_back((message, length));
        self.total_length += charged_length;

        true
    }
}

impl<Message: QueueableMessage> MessageReceiver<Message> {
    pub(super) fn enqueue_message(&self, message: Message) {
        let is_ok = {
            let mut queue = self.message_queue.lock();
            let length = match (&queue.filter, message.filter_bytes()) {
                (Some(filter), Some(bytes)) => {
                    let length = filter.keep_len(bytes);
                    if length == 0 {
                        return;
                    }
                    length
                }
                _ => message.total_len(),
            };
            queue.enqueue(message, length)
        };
        if is_ok {
            self.pollee.notify(IoEvents::IN);
        } else {
            self.pollee.notify(IoEvents::ERR);
        }
    }
}

pub(in crate::net) const NETLINK_DEFAULT_BUF_SIZE: usize = 65536;
